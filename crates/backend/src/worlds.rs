use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use bridge::{
    instance::{InstanceID, InstanceStatus},
    modal_action::{ModalAction, ProgressTrackerFinishType},
    safe_path::SafePath,
};
use nbt::NBT;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use walkdir::WalkDir;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::{BackendState, fs::FolderChanges};

// Mod loaders can store large registries in level.dat, so this needs to be higher than the default nbt capacity
const LEVEL_DAT_CAPACITY: usize = 100 * 1024 * 1024;

const MAX_WORLD_NAME_BYTES: usize = 1024;

const SESSION_LOCK: &str = "session.lock";

// Since 1.16, Minecraft writes this to session.lock and holds a lock on the file while the world is open.
// Older versions write a timestamp instead, and don't hold a lock
const SESSION_LOCK_CONTENT: &[u8] = "\u{2603}".as_bytes();

#[derive(Debug, thiserror::Error)]
pub enum WorldError {
    #[error("Unknown instance")]
    UnknownInstance,
    #[error("Not a valid world folder")]
    InvalidFolder,
    #[error("World name is invalid")]
    InvalidName,
    #[error("World is currently in use")]
    InUse,
    #[error("Cancelled")]
    Cancelled,
    #[error("Unable to back up a file because its path isn't valid unicode: {0:?}")]
    InvalidUnicode(PathBuf),
    #[error("Unable to update level.dat: {0:#}")]
    LevelDat(anyhow::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Unable to read world folder: {0}")]
    Walk(#[from] walkdir::Error),
    #[error("Unable to write backup: {0}")]
    Zip(#[from] zip::result::ZipError),
}

pub fn read_level_dat(path: &Path) -> anyhow::Result<NBT> {
    let compressed = std::fs::read(path)?;
    let decoder = flate2::bufread::GzDecoder::new(compressed.as_slice());

    let mut decompressed = Vec::new();
    decoder.take(LEVEL_DAT_CAPACITY as u64 + 1).read_to_end(&mut decompressed)?;
    if decompressed.len() > LEVEL_DAT_CAPACITY {
        anyhow::bail!("level.dat is too large");
    }

    nbt::decode::read_named_with_capacity(&mut decompressed.as_slice(), LEVEL_DAT_CAPACITY)
}

struct World {
    // Real path of the saves folder, which can be shared by many instances
    saves_path: PathBuf,
    folder: SafePath,
    backups_path: PathBuf,
    shares_running_instance: bool,
}

impl World {
    fn resolve(backend: &BackendState, id: InstanceID, folder: &SafePath) -> Result<Self, WorldError> {
        let instance_state = backend.instance_state.read();
        let instance = instance_state.instances.get(id).ok_or(WorldError::UnknownInstance)?;

        let saves_path = instance.saves_path.canonicalize()?;
        check_world_folder(&saves_path, folder)?;

        let shares_running_instance = instance_state.instances.iter().any(|instance| {
            instance.status() != InstanceStatus::NotRunning
                && instance.saves_path.canonicalize().is_ok_and(|path| path == saves_path)
        });

        Ok(Self {
            saves_path,
            folder: folder.clone(),
            backups_path: instance.dot_minecraft_path.join("backups"),
            shares_running_instance,
        })
    }

    fn path(&self) -> PathBuf {
        self.folder.to_path(&self.saves_path)
    }

    // Reload the world for every instance that shares the saves folder.
    // The file watcher can't be relied on, it only reports changes for one of the instances
    fn refresh(&self, backend: &Arc<BackendState>) {
        let removed = !self.path().exists();

        let mut instance_state = backend.instance_state.write();
        for instance in instance_state.instances.iter_mut() {
            if !instance.saves_path.canonicalize().is_ok_and(|path| path == self.saves_path) {
                continue;
            }
            if removed {
                let path = self.folder.to_path(&instance.saves_path);
                backend.file_watching.write().remove(&path);
            }
            instance.mark_world_dirty(backend, FolderChanges::single(self.folder.clone()), true);
        }
    }
}

fn check_world_folder(saves_path: &Path, folder: &SafePath) -> Result<(), WorldError> {
    // SafePath can be empty or have multiple components, which must not be treated as a world
    if folder.as_str().is_empty() || folder.file_name() != Some(folder.as_str()) {
        return Err(WorldError::InvalidFolder);
    }
    if !folder.to_path(saves_path).join("level.dat").is_file() {
        return Err(WorldError::InvalidFolder);
    }
    Ok(())
}

// Locks on unix are owned by the process, so they don't prevent the launcher from using a world twice
static WORLDS_IN_USE: Lazy<Mutex<HashSet<PathBuf>>> = Lazy::new(Default::default);

/// Prevents Minecraft from opening the world while the launcher is using it.
///
/// While this is held, session.lock must not be opened anywhere else in the launcher.
/// On unix, closing any handle to a file releases all locks that the process has on it.
#[derive(Debug)]
struct WorldLock {
    path: PathBuf,
    file: Option<File>,
}

impl WorldLock {
    fn acquire(world_path: &Path, shares_running_instance: bool) -> Result<Self, WorldError> {
        let path = world_path.canonicalize()?;
        if !WORLDS_IN_USE.lock().insert(path.clone()) {
            return Err(WorldError::InUse);
        }
        let mut this = Self { path, file: None };

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(this.path.join(SESSION_LOCK))?;
        if !try_lock_file(&file)? {
            return Err(WorldError::InUse);
        }

        let mut content = Vec::new();
        (&mut file).take(16).read_to_end(&mut content)?;
        this.file = Some(file);

        if content != SESSION_LOCK_CONTENT && shares_running_instance {
            return Err(WorldError::InUse);
        }

        Ok(this)
    }
}

impl Drop for WorldLock {
    fn drop(&mut self) {
        // The file must be closed first, otherwise it could release the lock of the next user
        self.file = None;
        WORLDS_IN_USE.lock().remove(&self.path);
    }
}

// File::try_lock uses flock on unix, which doesn't interact with the fcntl locks used by Java
#[cfg(unix)]
fn try_lock_file(file: &File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;

    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;

    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } != -1 {
        return Ok(true);
    }

    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EACCES | libc::EAGAIN) => Ok(false),
        _ => Err(err),
    }
}

#[cfg(windows)]
fn try_lock_file(file: &File) -> std::io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

pub fn rename_world(
    backend: &Arc<BackendState>,
    id: InstanceID,
    folder: &SafePath,
    name: &str,
) -> Result<(), WorldError> {
    let world = World::resolve(backend, id, folder)?;
    let lock = WorldLock::acquire(&world.path(), world.shares_running_instance)?;
    set_level_name(&world.path(), name)?;
    drop(lock);

    world.refresh(backend);
    Ok(())
}

fn set_level_name(world_path: &Path, name: &str) -> Result<(), WorldError> {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_WORLD_NAME_BYTES || name.contains(char::is_control) {
        return Err(WorldError::InvalidName);
    }

    let level_dat_path = world_path.join("level.dat");
    let bytes = encode_with_level_name(&level_dat_path, name).map_err(WorldError::LevelDat)?;

    // Minecraft falls back to level.dat_old if it is unable to read level.dat
    std::fs::copy(&level_dat_path, world_path.join("level.dat_old"))?;
    crate::fs::write_safe(&level_dat_path, &bytes)?;
    Ok(())
}

fn encode_with_level_name(level_dat_path: &Path, name: &str) -> anyhow::Result<Vec<u8>> {
    let mut level_dat = read_level_dat(level_dat_path)?;
    let mut root = level_dat.as_compound_mut().context("Unable to get root compound")?;
    let mut data = root.find_compound_mut("Data").context("Unable to get Data")?;
    data.insert_string("LevelName", name.to_string());

    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&nbt::encode::write_named(&level_dat))?;
    Ok(encoder.finish()?)
}

pub fn delete_world(
    backend: &Arc<BackendState>,
    id: InstanceID,
    folder: &SafePath,
    backup: bool,
    modal_action: &ModalAction,
) -> Result<(), WorldError> {
    let world = World::resolve(backend, id, folder)?;
    let lock = WorldLock::acquire(&world.path(), world.shares_running_instance)?;

    if backup {
        let backup_path = backup_world(&world.path(), folder, &world.backups_path, modal_action)?;
        backend.send.send_info(format!("World backed up to {}", backup_path.display()));
    }
    if modal_action.has_requested_cancel() {
        return Err(WorldError::Cancelled);
    }

    let result = remove_world(&world.path(), &backend.directories.temp_dir, lock);
    world.refresh(backend);
    result
}

fn remove_world(world_path: &Path, temp_dir: &Path, lock: WorldLock) -> Result<(), WorldError> {
    // Folders containing open files can't be moved or deleted on windows
    let lock = if cfg!(windows) {
        drop(lock);
        None
    } else {
        Some(lock)
    };

    // Move the world away first, so that a failure can't leave behind a partially deleted world
    _ = std::fs::create_dir_all(temp_dir);
    let removed_path = temp_dir.join(format!("deleted_world_{}", uuid::Uuid::new_v4()));
    match std::fs::rename(world_path, &removed_path) {
        Ok(()) => std::fs::remove_dir_all(&removed_path)?,
        Err(err) if err.kind() == ErrorKind::CrossesDevices => std::fs::remove_dir_all(world_path)?,
        Err(err) => return Err(err.into()),
    }

    drop(lock);
    Ok(())
}

// Uses the same location and layout as backups created by Minecraft
fn backup_world(
    world_path: &Path,
    folder: &SafePath,
    backups_path: &Path,
    modal_action: &ModalAction,
) -> Result<PathBuf, WorldError> {
    std::fs::create_dir_all(backups_path)?;

    let filename = format!("{}_{}.zip", chrono::Local::now().format("%Y-%m-%d_%H-%M-%S"), folder.as_str());
    let filename = crate::fs::unique_name(backups_path, &filename, false);
    let output = backups_path.join(&*filename);
    let mut temp_output = output.clone();
    temp_output.add_extension("new");

    let tracker = modal_action.push_tracker("Backing up world".into());
    let result = write_backup(world_path, folder, &temp_output, modal_action, |count, total| {
        tracker.set_total(total as usize);
        tracker.set_count(count as usize);
    })
    .and_then(|_| Ok(std::fs::rename(&temp_output, &output)?));

    tracker.set_finished(match &result {
        Ok(()) => ProgressTrackerFinishType::Normal,
        Err(WorldError::Cancelled) => ProgressTrackerFinishType::Fast,
        Err(_) => ProgressTrackerFinishType::Error,
    });

    if let Err(err) = result {
        _ = std::fs::remove_file(&temp_output);
        return Err(err);
    }
    Ok(output)
}

fn write_backup(
    world_path: &Path,
    folder: &SafePath,
    output: &Path,
    modal_action: &ModalAction,
    progress: impl Fn(u64, u64),
) -> Result<(), WorldError> {
    let check_cancel = || {
        if modal_action.has_requested_cancel() {
            Err(WorldError::Cancelled)
        } else {
            Ok(())
        }
    };

    // The world might be deleted after the backup, so any file that can't be included must cause an error
    let mut entries = Vec::new();
    let mut total_bytes = 0;
    for entry in WalkDir::new(world_path).min_depth(1).follow_links(true) {
        check_cancel()?;
        let entry = entry?;
        let relative = entry.path().strip_prefix(world_path).expect("entry is inside of the world");

        // Reading session.lock would release the lock, see WorldLock
        if relative == Path::new(SESSION_LOCK) {
            continue;
        }

        let mut name = folder.as_str().to_string();
        for component in relative.components() {
            let component = component.as_os_str().to_str();
            name.push('/');
            name.push_str(component.ok_or_else(|| WorldError::InvalidUnicode(relative.to_path_buf()))?);
        }

        if entry.file_type().is_file() {
            total_bytes += entry.metadata()?.len();
        }
        entries.push((name, entry));
    }

    let mut zip = ZipWriter::new(File::create(output)?);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let mut written_bytes = 0;
    let mut buffer = vec![0_u8; 128 * 1024];
    progress(written_bytes, total_bytes);

    for (name, entry) in entries {
        check_cancel()?;
        if entry.file_type().is_dir() {
            zip.add_directory(name, options)?;
            continue;
        }

        let mut input = File::open(entry.path())?;
        // Leave some room, since the compressed size can be larger than the original size
        let needs_zip64 = input.metadata()?.len() >= u32::MAX as u64 / 2;
        zip.start_file(name, options.large_file(needs_zip64))?;
        loop {
            check_cancel()?;
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            zip.write_all(&buffer[..read])?;
            written_bytes += read as u64;
            progress(written_bytes, total_bytes);
        }
    }

    zip.finish()?.sync_all()?;
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub struct TestDir(pub PathBuf);

    impl TestDir {
        pub fn new() -> Self {
            let path = std::env::temp_dir().join(format!("pandora_test_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        pub fn create_world(&self, folder: &str, last_played: i64, registry_entries: usize) -> PathBuf {
            let mut nbt = NBT::new();
            let mut root = nbt.as_compound_mut().unwrap();
            let mut data = root.create_compound("Data");
            data.insert_string("LevelName", format!("Name of {folder}"));
            data.insert_long("LastPlayed", last_played);
            data.create_compound("Version").insert_string("Name", "1.21.1".to_string());
            let mut registry = root.create_list("Registry", nbt::TAG_COMPOUND_ID);
            for i in 0..registry_entries {
                registry.create_compound().insert_string("K", format!("examplemod:block_{i}"));
            }

            let world = self.0.join(folder);
            std::fs::create_dir(&world).unwrap();
            let file = File::create(world.join("level.dat")).unwrap();
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            encoder.write_all(&nbt::encode::write_named(&nbt)).unwrap();
            encoder.finish().unwrap();
            world
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn list(path: &Path) -> Vec<String> {
        let mut names: Vec<_> = path
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn test_check_world_folder() {
        let dir = TestDir::new();
        dir.create_world("world", 0, 0);
        let nested = dir.create_world("nested", 0, 0);
        std::fs::rename(dir.create_world("inner", 0, 0), nested.join("inner")).unwrap();
        std::fs::create_dir(dir.0.join("not_a_world")).unwrap();
        // Makes sure that "." isn't just rejected because of the missing level.dat
        std::fs::write(dir.0.join("level.dat"), b"").unwrap();

        let check = |folder: &str| check_world_folder(&dir.0, &SafePath::new(folder).unwrap());
        assert!(check("world").is_ok());
        assert!(check(".").is_err());
        assert!(check("nested/inner").is_err());
        assert!(check("not_a_world").is_err());
        assert!(check("missing").is_err());
        assert!(SafePath::new("..").is_none());
    }

    #[test]
    fn test_rename() {
        let dir = TestDir::new();
        let world = dir.create_world("world", 123, 10);
        let original_bytes = std::fs::read(world.join("level.dat")).unwrap();
        let mut expected = read_level_dat(&world.join("level.dat")).unwrap();

        let name = "Wörld \u{1F600}";
        set_level_name(&world, &format!("  {name} ")).unwrap();

        // Everything except for the name must be the same
        expected
            .as_compound_mut()
            .unwrap()
            .find_compound_mut("Data")
            .unwrap()
            .insert_string("LevelName", name.to_string());
        assert_eq!(read_level_dat(&world.join("level.dat")).unwrap(), expected);
        assert_eq!(std::fs::read(world.join("level.dat_old")).unwrap(), original_bytes);
        assert_eq!(list(&world), ["level.dat", "level.dat_old"]);

        for invalid in ["", "  ", "a\nb", &"a".repeat(MAX_WORLD_NAME_BYTES + 1)] {
            assert!(matches!(set_level_name(&world, invalid), Err(WorldError::InvalidName)));
        }
        assert_eq!(read_level_dat(&world.join("level.dat")).unwrap(), expected);
    }

    #[test]
    fn test_lock_is_exclusive() {
        let dir = TestDir::new();
        let world = dir.create_world("world", 0, 0);

        let lock = WorldLock::acquire(&world, false).unwrap();
        assert!(matches!(WorldLock::acquire(&world, false), Err(WorldError::InUse)));
        drop(lock);
        drop(WorldLock::acquire(&world, false).unwrap());
    }

    #[test]
    fn test_running_instance_only_matters_for_old_worlds() {
        let dir = TestDir::new();
        let world = dir.create_world("world", 0, 0);

        std::fs::write(world.join(SESSION_LOCK), 1234_u64.to_be_bytes()).unwrap();
        assert!(matches!(WorldLock::acquire(&world, true), Err(WorldError::InUse)));
        drop(WorldLock::acquire(&world, false).unwrap());

        std::fs::write(world.join(SESSION_LOCK), SESSION_LOCK_CONTENT).unwrap();
        drop(WorldLock::acquire(&world, true).unwrap());
    }

    #[test]
    fn test_remove() {
        let dir = TestDir::new();
        let world = dir.create_world("world", 0, 0);
        std::fs::create_dir(world.join("region")).unwrap();
        std::fs::write(world.join("region/r.0.0.mca"), b"region").unwrap();
        let temp_dir = dir.0.join("temp");

        let lock = WorldLock::acquire(&world, false).unwrap();
        remove_world(&world, &temp_dir, lock).unwrap();
        assert!(!world.exists());
        assert!(list(&temp_dir).is_empty());
        assert!(WORLDS_IN_USE.lock().iter().all(|path| path != &world));
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_keeps_target_of_symlink() {
        let dir = TestDir::new();
        let target = dir.create_world("target", 0, 0);
        let link = dir.0.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let lock = WorldLock::acquire(&link, false).unwrap();
        remove_world(&link, &dir.0.join("temp"), lock).unwrap();
        assert!(link.symlink_metadata().is_err());
        assert!(target.join("level.dat").is_file());
    }

    #[test]
    fn test_backup() {
        let dir = TestDir::new();
        let world = dir.create_world("my.world", 0, 0);
        std::fs::create_dir_all(world.join("dimensions/empty")).unwrap();
        let region: Vec<u8> = (0..300_000_u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(world.join("dimensions/r.0.0.mca"), &region).unwrap();
        let folder = SafePath::new("my.world").unwrap();
        let backups = dir.0.join("backups");

        let _lock = WorldLock::acquire(&world, false).unwrap();
        let first = backup_world(&world, &folder, &backups, &ModalAction::default()).unwrap();
        let second = backup_world(&world, &folder, &backups, &ModalAction::default()).unwrap();
        assert_ne!(first, second);
        assert_eq!(list(&backups).len(), 2);

        let mut archive = zip::ZipArchive::new(File::open(first).unwrap()).unwrap();
        let mut names: Vec<_> = archive.file_names().map(str::to_string).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "my.world/dimensions/",
                "my.world/dimensions/empty/",
                "my.world/dimensions/r.0.0.mca",
                "my.world/level.dat",
            ]
        );

        let mut content = Vec::new();
        archive
            .by_name("my.world/dimensions/r.0.0.mca")
            .unwrap()
            .read_to_end(&mut content)
            .unwrap();
        assert_eq!(content, region);
    }

    #[test]
    fn test_cancelled_backup_leaves_nothing_behind() {
        let dir = TestDir::new();
        let world = dir.create_world("world", 0, 0);
        let backups = dir.0.join("backups");

        let modal_action = ModalAction::default();
        modal_action.request_cancel.cancel();
        let result = backup_world(&world, &SafePath::new("world").unwrap(), &backups, &modal_action);
        assert!(matches!(result, Err(WorldError::Cancelled)));
        assert!(list(&backups).is_empty());
    }
}
