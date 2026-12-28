use std::{
    collections::{BTreeSet, HashSet},
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use bridge::{
    instance::{InstanceID, InstanceStatus, InstanceWorldSummary},
    modal_action::{ModalAction, ProgressTrackerFinishType},
    safe_path::SafePath,
};
use nbt::NBT;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use walkdir::WalkDir;
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

use crate::{BackendState, BackendStateInstances, fs::FolderChanges};

// Mod loaders can store large registries in level.dat, so this needs to be higher than the default nbt capacity
const LEVEL_DAT_CAPACITY: usize = 100 * 1024 * 1024;

const MAX_WORLD_NAME_BYTES: usize = 1024;

// Leaves enough room for a suffix that makes the name unique
const MAX_WORLD_FOLDER_CHARS: usize = 48;

const LEVEL_DAT: &str = "level.dat";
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
    #[error("No worlds found in {0:?}")]
    NoWorldsFound(PathBuf),
    #[error("Unable to import a file from the zip: {0:?}")]
    UnsupportedZipEntry(String),
    #[error("Unable to read the world, it might be damaged or not from Java Edition: {0:#}")]
    InvalidWorld(anyhow::Error),
    #[error("Unable to update level.dat: {0:#}")]
    LevelDat(anyhow::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Unable to read world folder: {0}")]
    Walk(#[from] walkdir::Error),
    #[error("Unable to process zip file: {0}")]
    Zip(#[from] zip::result::ZipError),
}

/// Runs an action without blocking the backend, and shows the result in the modal
pub fn spawn_action(
    backend: Arc<BackendState>,
    modal_action: ModalAction,
    description: &'static str,
    action: impl FnOnce(&Arc<BackendState>, &ModalAction) -> Result<(), WorldError> + Send + 'static,
) {
    tokio::task::spawn_blocking(move || match action(&backend, &modal_action) {
        Ok(()) | Err(WorldError::Cancelled) => modal_action.set_finished(),
        Err(err) => {
            log::error!("Unable to {description}: {err:?}");
            modal_action.set_finished_with_error(err.to_string().into());
        },
    });
}

fn check_cancel(modal_action: &ModalAction) -> Result<(), WorldError> {
    if modal_action.has_requested_cancel() {
        Err(WorldError::Cancelled)
    } else {
        Ok(())
    }
}

// Shows a progress bar while the action is running. The arguments of the progress function are the current and total
// amount of bytes
fn with_progress<T>(
    modal_action: &ModalAction,
    title: &str,
    action: impl FnOnce(&dyn Fn(u64, u64)) -> Result<T, WorldError>,
) -> Result<T, WorldError> {
    let tracker = modal_action.push_tracker(title.into());
    let result = action(&|count, total| {
        tracker.set_total(total as usize);
        tracker.set_count(count as usize);
    });
    tracker.set_finished(match &result {
        Ok(_) => ProgressTrackerFinishType::Normal,
        Err(WorldError::Cancelled) => ProgressTrackerFinishType::Fast,
        Err(_) => ProgressTrackerFinishType::Error,
    });
    result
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

        let shares_running_instance = is_used_by_running_instance(&instance_state, &saves_path);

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

    fn refresh(&self, backend: &Arc<BackendState>) {
        refresh_world(backend, &self.saves_path, &self.folder);
    }
}

fn is_used_by_running_instance(instance_state: &BackendStateInstances, saves_path: &Path) -> bool {
    instance_state.instances.iter().any(|instance| {
        instance.status() != InstanceStatus::NotRunning
            && instance.saves_path.canonicalize().is_ok_and(|path| path == saves_path)
    })
}

// Reload the world for every instance that shares the saves folder, without waiting for the file watcher
fn refresh_world(backend: &Arc<BackendState>, saves_path: &Path, folder: &SafePath) {
    let removed = !folder.to_path(saves_path).exists();

    let mut instance_state = backend.instance_state.write();
    for instance in instance_state.instances.iter_mut() {
        if !instance.saves_path.canonicalize().is_ok_and(|path| path == saves_path) {
            continue;
        }
        if removed {
            let path = folder.to_path(&instance.saves_path);
            backend.file_watching.write().remove(&path);
        }
        instance.mark_world_dirty(backend, FolderChanges::single(folder.clone()), true);
    }
}

// Returns the real path of the saves folder, which is created if the instance doesn't have one yet
fn prepare_saves_folder(backend: &BackendState, id: InstanceID) -> Result<PathBuf, WorldError> {
    let instance_state = backend.instance_state.read();
    let instance = instance_state.instances.get(id).ok_or(WorldError::UnknownInstance)?;
    std::fs::create_dir_all(&instance.saves_path)?;
    Ok(instance.saves_path.canonicalize()?)
}

fn check_world_folder(saves_path: &Path, folder: &SafePath) -> Result<(), WorldError> {
    // SafePath can be empty or have multiple components, which must not be treated as a world
    if folder.as_str().is_empty() || folder.file_name() != Some(folder.as_str()) {
        return Err(WorldError::InvalidFolder);
    }
    if !folder.to_path(saves_path).join(LEVEL_DAT).is_file() {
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

    // Avoids changing folders which don't belong to the launcher
    fn acquire_if_present(world_path: &Path, shares_running_instance: bool) -> Result<Option<Self>, WorldError> {
        if !world_path.join(SESSION_LOCK).is_file() {
            return Ok(None);
        }
        match Self::acquire(world_path, shares_running_instance) {
            // Minecraft can't use the world either if session.lock isn't writable
            Err(WorldError::Io(err))
                if matches!(err.kind(), ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem) =>
            {
                Ok(None)
            },
            result => result.map(Some),
        }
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

fn check_level_name(name: &str) -> Result<&str, WorldError> {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_WORLD_NAME_BYTES || name.contains(char::is_control) {
        return Err(WorldError::InvalidName);
    }
    Ok(name)
}

fn set_level_name(world_path: &Path, name: &str) -> Result<(), WorldError> {
    let name = check_level_name(name)?;

    let level_dat_path = world_path.join(LEVEL_DAT);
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
        let backup_path = create_backup(&world.path(), folder, &world.backups_path, modal_action)?;
        backend.send.send_info(format!("World backed up to {}", backup_path.display()));
    }
    check_cancel(modal_action)?;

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

pub fn backup_world(
    backend: &Arc<BackendState>,
    id: InstanceID,
    folder: &SafePath,
    modal_action: &ModalAction,
) -> Result<(), WorldError> {
    let world = World::resolve(backend, id, folder)?;
    let _lock = WorldLock::acquire(&world.path(), world.shares_running_instance)?;

    let backup_path = create_backup(&world.path(), folder, &world.backups_path, modal_action)?;
    backend.send.send_success(format!("World backed up to {}", backup_path.display()));
    Ok(())
}

// Uses the same location and layout as backups created by Minecraft
fn create_backup(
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

    let result = with_progress(modal_action, "Backing up world", |progress| {
        write_backup(world_path, folder, &temp_output, modal_action, progress)?;
        Ok(std::fs::rename(&temp_output, &output)?)
    });

    if let Err(err) = result {
        _ = std::fs::remove_file(&temp_output);
        return Err(err);
    }
    Ok(output)
}

struct WorldFile {
    path: PathBuf,
    relative: PathBuf,
    is_dir: bool,
    size: u64,
}

// The original might be deleted afterwards, so any file that can't be included must cause an error
fn list_world_files(world_path: &Path, modal_action: &ModalAction) -> Result<Vec<WorldFile>, WorldError> {
    let mut files = Vec::new();
    for entry in WalkDir::new(world_path).min_depth(1).follow_links(true) {
        check_cancel(modal_action)?;
        let entry = entry?;
        let relative = entry.path().strip_prefix(world_path).expect("entry is inside of the world").to_path_buf();

        // Reading session.lock would release the lock, see WorldLock
        if relative == Path::new(SESSION_LOCK) {
            continue;
        }

        let is_dir = entry.file_type().is_dir();
        let size = if is_dir { 0 } else { entry.metadata()?.len() };
        files.push(WorldFile {
            path: entry.into_path(),
            relative,
            is_dir,
            size,
        });
    }
    Ok(files)
}

// Copies the content of many files, while updating the progress and checking if the action was cancelled
struct Copier<'a> {
    modal_action: &'a ModalAction,
    progress: &'a dyn Fn(u64, u64),
    copied_bytes: u64,
    total_bytes: u64,
    buffer: Vec<u8>,
}

impl<'a> Copier<'a> {
    fn new(modal_action: &'a ModalAction, progress: &'a dyn Fn(u64, u64), total_bytes: u64) -> Self {
        progress(0, total_bytes);
        Self {
            modal_action,
            progress,
            copied_bytes: 0,
            total_bytes,
            buffer: vec![0_u8; 128 * 1024],
        }
    }

    fn copy(&mut self, input: &mut impl Read, output: &mut impl Write) -> Result<(), WorldError> {
        loop {
            check_cancel(self.modal_action)?;
            let read = input.read(&mut self.buffer)?;
            if read == 0 {
                return Ok(());
            }
            output.write_all(&self.buffer[..read])?;
            self.add_progress(read as u64);
        }
    }

    fn add_progress(&mut self, bytes: u64) {
        self.copied_bytes += bytes;
        (self.progress)(self.copied_bytes, self.total_bytes);
    }
}

fn write_backup(
    world_path: &Path,
    folder: &SafePath,
    output: &Path,
    modal_action: &ModalAction,
    progress: &dyn Fn(u64, u64),
) -> Result<(), WorldError> {
    let files = list_world_files(world_path, modal_action)?;

    let mut zip = ZipWriter::new(File::create(output)?);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let mut copier = Copier::new(modal_action, progress, files.iter().map(|file| file.size).sum());
    for file in files {
        check_cancel(modal_action)?;

        let mut name = folder.as_str().to_string();
        for component in file.relative.components() {
            let component = component.as_os_str().to_str();
            name.push('/');
            name.push_str(component.ok_or_else(|| WorldError::InvalidUnicode(file.relative.clone()))?);
        }

        if file.is_dir {
            zip.add_directory(name, options)?;
            continue;
        }

        let mut input = File::open(&file.path)?;
        // Leave some room, since the compressed size can be larger than the original size
        let needs_zip64 = input.metadata()?.len() >= u32::MAX as u64 / 2;
        zip.start_file(name, options.large_file(needs_zip64))?;
        copier.copy(&mut input, &mut zip)?;
    }

    zip.finish()?.sync_all()?;
    Ok(())
}

// A world that is created outside of the saves folder, so that Minecraft and the launcher can't see it until it's done
struct StagedWorld {
    temp_dir: PathBuf,
    folder: SafePath,
}

impl StagedWorld {
    fn new(temp_dir: &Path) -> Result<Self, WorldError> {
        let folder = SafePath::new(&format!("new_world_{}", uuid::Uuid::new_v4())).ok_or(WorldError::InvalidFolder)?;
        let this = Self {
            temp_dir: temp_dir.to_path_buf(),
            folder,
        };
        std::fs::create_dir_all(this.path())?;
        Ok(this)
    }

    fn path(&self) -> PathBuf {
        self.folder.to_path(&self.temp_dir)
    }

    // Fails if the launcher wouldn't be able to show the world
    fn read_summary(&self) -> Result<InstanceWorldSummary, WorldError> {
        crate::instance::load_world_summary(&self.temp_dir, self.folder.clone()).map_err(WorldError::InvalidWorld)
    }

    fn move_to_saves(&self, saves_path: &Path, folder_name: &str) -> Result<SafePath, WorldError> {
        let folder_name = sanitize_folder_name(folder_name);
        let folder_name = crate::fs::unique_name(saves_path, &folder_name, true);
        let folder = SafePath::new(&folder_name).ok_or(WorldError::InvalidFolder)?;
        crate::fs::rename_with_fallback_across_devices(&self.path(), &folder.to_path(saves_path))?;
        Ok(folder)
    }
}

impl Drop for StagedWorld {
    fn drop(&mut self) {
        let path = self.path();
        if path.exists()
            && let Err(err) = std::fs::remove_dir_all(&path)
        {
            log::error!("Unable to remove temporary world {path:?}: {err:?}");
        }
    }
}

fn sanitize_folder_name(name: &str) -> String {
    let shortened: String = name.trim().chars().take(MAX_WORLD_FOLDER_CHARS).collect();
    let options = sanitize_filename::Options {
        windows: true,
        truncate: true,
        replacement: "_",
    };
    let sanitized = sanitize_filename::sanitize_with_options(shortened, options);
    let sanitized = sanitized.trim();

    // Must be a single component, otherwise the launcher isn't able to manage the world
    if SafePath::new(sanitized).is_some_and(|path| path.as_str() == sanitized && path.file_name() == Some(sanitized)) {
        sanitized.to_string()
    } else {
        "World".to_string()
    }
}

fn copy_world_files(
    world_path: &Path,
    output: &Path,
    modal_action: &ModalAction,
    progress: &dyn Fn(u64, u64),
) -> Result<(), WorldError> {
    let files = list_world_files(world_path, modal_action)?;

    let mut copier = Copier::new(modal_action, progress, files.iter().map(|file| file.size).sum());
    for file in files {
        check_cancel(modal_action)?;
        let output = output.join(&file.relative);

        if file.is_dir {
            std::fs::create_dir(&output)?;
            continue;
        }

        // Permissions are kept by reflink, but a world with read-only files can't be played
        let is_readonly = std::fs::metadata(&file.path)?.permissions().readonly();
        if !is_readonly && reflink_copy::reflink(&file.path, &output).is_ok() {
            copier.add_progress(file.size);
            continue;
        }

        copier.copy(&mut File::open(&file.path)?, &mut File::create(&output)?)?;
    }
    Ok(())
}

pub fn copy_world(
    backend: &Arc<BackendState>,
    id: InstanceID,
    folder: &SafePath,
    target: InstanceID,
    name: &str,
    modal_action: &ModalAction,
) -> Result<(), WorldError> {
    let world = World::resolve(backend, id, folder)?;
    let target_saves_path = prepare_saves_folder(backend, target)?;

    let new_folder = {
        let _lock = WorldLock::acquire(&world.path(), world.shares_running_instance)?;
        copy_world_to(
            &world.saves_path,
            folder,
            &target_saves_path,
            name,
            &backend.directories.temp_dir,
            modal_action,
        )?
    };

    refresh_world(backend, &target_saves_path, &new_folder);
    if let Some(instance) = backend.instance_state.read().instances.get(target) {
        backend.send.send_success(format!("World copied to {}", instance.name));
    }
    Ok(())
}

fn copy_world_to(
    saves_path: &Path,
    folder: &SafePath,
    target_saves_path: &Path,
    name: &str,
    temp_dir: &Path,
    modal_action: &ModalAction,
) -> Result<SafePath, WorldError> {
    let summary = crate::instance::load_world_summary(saves_path, folder.clone()).map_err(WorldError::InvalidWorld)?;

    // Some mods store data by the name of the folder, so it's kept if the world isn't renamed
    let new_name = if *summary.title == *name {
        None
    } else {
        Some(check_level_name(name)?)
    };

    let staged = StagedWorld::new(temp_dir)?;
    with_progress(modal_action, "Copying world", |progress| {
        copy_world_files(&folder.to_path(saves_path), &staged.path(), modal_action, progress)
    })?;
    if let Some(name) = new_name {
        set_level_name(&staged.path(), name)?;
    }

    check_cancel(modal_action)?;
    staged.move_to_saves(target_saves_path, new_name.unwrap_or(folder.as_str()))
}

/// Every path can be a zip file, a world folder, or a folder that contains worlds
pub fn import_worlds(
    backend: &Arc<BackendState>,
    id: InstanceID,
    paths: &[Arc<Path>],
    modal_action: &ModalAction,
) -> Result<(), WorldError> {
    let importer = WorldImporter {
        saves_path: &prepare_saves_folder(backend, id)?,
        temp_dir: &backend.directories.temp_dir,
        is_saves_path_running: &|path| is_used_by_running_instance(&backend.instance_state.read(), path),
        modal_action,
    };

    let mut titles = Vec::new();
    let result = paths.iter().try_for_each(|path| {
        importer.import(path, &mut |folder, title| {
            refresh_world(backend, importer.saves_path, &folder);
            titles.push(title);
        })
    });

    // Some worlds might have been imported before an error occurred
    match titles.as_slice() {
        [] => {},
        [title] => backend.send.send_success(format!("Imported world '{title}'")),
        titles => backend.send.send_success(format!("Imported {} worlds", titles.len())),
    }
    result
}

struct WorldImporter<'a> {
    saves_path: &'a Path,
    temp_dir: &'a Path,
    is_saves_path_running: &'a dyn Fn(&Path) -> bool,
    modal_action: &'a ModalAction,
}

impl WorldImporter<'_> {
    fn import(&self, path: &Path, on_imported: &mut dyn FnMut(SafePath, Arc<str>)) -> Result<(), WorldError> {
        if path.is_dir() {
            let worlds = find_worlds_in_folder(path)?;
            if worlds.is_empty() {
                return Err(WorldError::NoWorldsFound(path.to_path_buf()));
            }
            for world_path in worlds {
                // Makes sure that the path has a name, even if it's something like "."
                let world_path = world_path.canonicalize()?;
                let shares_running_instance = world_path.parent().is_some_and(self.is_saves_path_running);
                let _lock = WorldLock::acquire_if_present(&world_path, shares_running_instance)?;

                let name = world_path.file_name().unwrap_or_default().to_string_lossy();
                self.import_world(&name, on_imported, |output, progress| {
                    copy_world_files(&world_path, output, self.modal_action, progress)
                })?;
            }
        } else {
            let mut archive = ZipArchive::new(std::io::BufReader::new(File::open(path)?))?;
            let entries = list_zip_entries(&mut archive)?;
            let worlds = find_worlds_in_zip(&entries);
            if worlds.is_empty() {
                return Err(WorldError::NoWorldsFound(path.to_path_buf()));
            }
            for world_path in worlds {
                // The name of the zip is used if the files aren't inside of a folder
                let name = world_path.file_name().or(path.file_stem()).unwrap_or_default().to_string_lossy();
                self.import_world(&name, on_imported, |output, progress| {
                    extract_world_files(&mut archive, &entries, &world_path, output, self.modal_action, progress)
                })?;
            }
        }
        Ok(())
    }

    fn import_world(
        &self,
        folder_name: &str,
        on_imported: &mut dyn FnMut(SafePath, Arc<str>),
        write_files: impl FnOnce(&Path, &dyn Fn(u64, u64)) -> Result<(), WorldError>,
    ) -> Result<(), WorldError> {
        let staged = StagedWorld::new(self.temp_dir)?;
        with_progress(self.modal_action, &format!("Importing {folder_name}"), |progress| {
            write_files(&staged.path(), progress)
        })?;

        // An unnamed world uses the name of its folder as the title, which is only known after moving it
        staged.read_summary()?;
        check_cancel(self.modal_action)?;
        let folder = staged.move_to_saves(self.saves_path, folder_name)?;

        let title = crate::instance::load_world_summary(self.saves_path, folder.clone())
            .map_err(WorldError::InvalidWorld)?
            .title;
        on_imported(folder, title);
        Ok(())
    }
}

// The folder can also be a saves folder, .minecraft folder or instance folder
fn find_worlds_in_folder(path: &Path) -> Result<Vec<PathBuf>, WorldError> {
    let is_world = |path: &Path| path.join(LEVEL_DAT).is_file();

    if is_world(path) {
        return Ok(vec![path.to_path_buf()]);
    }

    for parent in [
        path.to_path_buf(),
        path.join("saves"),
        path.join(".minecraft").join("saves"),
    ] {
        if !parent.is_dir() {
            continue;
        }
        let mut worlds = Vec::new();
        for entry in std::fs::read_dir(parent)? {
            let path = entry?.path();
            if is_world(&path) {
                worlds.push(path);
            }
        }
        if !worlds.is_empty() {
            worlds.sort();
            return Ok(worlds);
        }
    }

    Ok(Vec::new())
}

struct ZipEntry {
    index: usize,
    path: PathBuf,
    size: u64,
}

fn list_zip_entries<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Result<Vec<ZipEntry>, WorldError> {
    let mut entries = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let file = archive.by_index_raw(index)?;
        // Prevents paths that point outside of the zip
        let Some(path) = file.enclosed_name() else {
            return Err(WorldError::UnsupportedZipEntry(file.name().to_string()));
        };
        entries.push(ZipEntry {
            index,
            path,
            size: file.size(),
        });
    }
    Ok(entries)
}

// Returns the folders that contain a level.dat. Folders inside of another world are part of that world
fn find_worlds_in_zip(entries: &[ZipEntry]) -> Vec<PathBuf> {
    let folders: BTreeSet<&Path> = entries
        .iter()
        .filter(|entry| entry.path.file_name() == Some(OsStr::new(LEVEL_DAT)))
        .filter_map(|entry| entry.path.parent())
        .collect();

    folders
        .iter()
        .filter(|folder| !folder.ancestors().skip(1).any(|ancestor| folders.contains(ancestor)))
        .map(|folder| folder.to_path_buf())
        .collect()
}

fn extract_world_files<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    entries: &[ZipEntry],
    world_path: &Path,
    output: &Path,
    modal_action: &ModalAction,
    progress: &dyn Fn(u64, u64),
) -> Result<(), WorldError> {
    let files: Vec<_> = entries
        .iter()
        .filter_map(|entry| Some((entry, entry.path.strip_prefix(world_path).ok()?)))
        .filter(|(_, relative)| !relative.as_os_str().is_empty() && *relative != Path::new(SESSION_LOCK))
        .collect();

    let mut copier = Copier::new(modal_action, progress, files.iter().map(|(entry, _)| entry.size).sum());
    for (entry, relative) in files {
        check_cancel(modal_action)?;
        let mut file = archive.by_index(entry.index)?;
        let output = output.join(relative);

        // Could point to any file on the computer
        if file.is_symlink() {
            return Err(WorldError::UnsupportedZipEntry(file.name().to_string()));
        }
        if file.is_dir() {
            std::fs::create_dir_all(&output)?;
            continue;
        }
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }
        copier.copy(&mut file, &mut File::create(&output)?)?;
    }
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
        let first = create_backup(&world, &folder, &backups, &ModalAction::default()).unwrap();
        let second = create_backup(&world, &folder, &backups, &ModalAction::default()).unwrap();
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
        let result = create_backup(&world, &SafePath::new("world").unwrap(), &backups, &modal_action);
        assert!(matches!(result, Err(WorldError::Cancelled)));
        assert!(list(&backups).is_empty());
    }

    fn level_name(world: &Path) -> String {
        let nbt = read_level_dat(&world.join(LEVEL_DAT)).unwrap();
        nbt.as_compound()
            .unwrap()
            .find_compound("Data")
            .unwrap()
            .find_string("LevelName")
            .unwrap()
            .to_string()
    }

    #[test]
    fn test_sanitize_folder_name() {
        assert_eq!(sanitize_folder_name(" New World "), "New World");
        assert_eq!(sanitize_folder_name("a/b:c"), "a_b_c");
        assert_eq!(sanitize_folder_name("Wörld \u{1F600}"), "Wörld \u{1F600}");
        for name in ["", "..", "con", "World...", "\u{1F600}".repeat(300).as_str()] {
            let sanitized = sanitize_folder_name(name);
            assert!(!sanitized.is_empty() && sanitized.len() < 230);
            assert_eq!(SafePath::new(&sanitized).unwrap().file_name(), Some(sanitized.as_str()));
        }
    }

    #[test]
    fn test_copy() {
        let dir = TestDir::new();
        let world = dir.create_world("world", 123, 10);
        std::fs::create_dir_all(world.join("region/empty")).unwrap();
        std::fs::write(world.join("region/r.0.0.mca"), b"region").unwrap();
        std::fs::write(world.join(SESSION_LOCK), SESSION_LOCK_CONTENT).unwrap();
        let temp_dir = dir.0.join("temp");
        let target = dir.0.join("target");
        std::fs::create_dir(&target).unwrap();
        let folder = SafePath::new("world").unwrap();

        let _lock = WorldLock::acquire(&world, false).unwrap();
        let copy = |target: &Path, name: &str, modal_action: &ModalAction| {
            copy_world_to(&dir.0, &folder, target, name, &temp_dir, modal_action)
        };

        // Keeps the folder name if the world isn't renamed
        let copied = copy(&target, "Name of world", &ModalAction::default()).unwrap();
        assert_eq!(copied.as_str(), "world");
        let copied = target.join("world");
        assert_eq!(list(&copied), ["level.dat", "region"]);
        assert_eq!(list(&copied.join("region")), ["empty", "r.0.0.mca"]);
        assert_eq!(std::fs::read(copied.join("region/r.0.0.mca")).unwrap(), b"region");
        assert_eq!(
            std::fs::read(copied.join(LEVEL_DAT)).unwrap(),
            std::fs::read(world.join(LEVEL_DAT)).unwrap()
        );

        let copied = copy(&target, "Name of world", &ModalAction::default()).unwrap();
        assert_eq!(copied.as_str(), "world (1)");

        let copied = copy(&dir.0, "My: Copy", &ModalAction::default()).unwrap();
        assert_eq!(copied.as_str(), "My_ Copy");
        assert_eq!(level_name(&dir.0.join("My_ Copy")), "My: Copy");
        assert_eq!(level_name(&world), "Name of world");

        assert!(matches!(copy(&target, " ", &ModalAction::default()), Err(WorldError::InvalidName)));
        let cancelled = ModalAction::default();
        cancelled.request_cancel.cancel();
        assert!(matches!(copy(&target, "Cancelled", &cancelled), Err(WorldError::Cancelled)));

        assert_eq!(list(&target), ["world", "world (1)"]);
        assert!(list(&temp_dir).is_empty());
    }

    fn import(dir: &TestDir, path: &Path) -> Result<Vec<(String, String)>, WorldError> {
        let saves_path = dir.0.join("imported");
        let temp_dir = dir.0.join("temp");
        std::fs::create_dir_all(&saves_path).unwrap();

        let mut imported = Vec::new();
        let result = WorldImporter {
            saves_path: &saves_path,
            temp_dir: &temp_dir,
            is_saves_path_running: &|_| false,
            modal_action: &ModalAction::default(),
        }
        .import(path, &mut |folder, title| imported.push((folder.as_str().to_string(), title.to_string())));

        assert!(!temp_dir.exists() || list(&temp_dir).is_empty());
        result.map(|_| imported)
    }

    fn create_zip(path: &Path, files: &[(&str, &[u8])]) {
        let mut zip = ZipWriter::new(File::create(path).unwrap());
        for (name, content) in files {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(content).unwrap();
        }
        zip.finish().unwrap();
    }

    fn world(folder: &str, name: &str) -> (String, String) {
        (folder.to_string(), name.to_string())
    }

    #[test]
    fn test_import_folder() {
        let dir = TestDir::new();
        let saves = dir.0.join("instance/.minecraft/saves");
        std::fs::create_dir_all(&saves).unwrap();
        for name in ["first", "second"] {
            std::fs::rename(dir.create_world(name, 0, 0), saves.join(name)).unwrap();
        }

        assert_eq!(import(&dir, &saves.join("first")).unwrap(), [world("first", "Name of first")]);
        // Nothing should be added to a folder that doesn't belong to the launcher
        assert_eq!(list(&saves.join("first")), ["level.dat"]);

        for path in [saves.clone(), dir.0.join("instance/.minecraft"), dir.0.join("instance")] {
            let imported = import(&dir, &path).unwrap();
            assert_eq!(imported.len(), 2);
            assert_eq!(imported[0].1, "Name of first");
            assert_eq!(imported[1].1, "Name of second");
        }

        std::fs::create_dir(dir.0.join("empty")).unwrap();
        assert!(matches!(import(&dir, &dir.0.join("empty")), Err(WorldError::NoWorldsFound(_))));

        let _lock = WorldLock::acquire(&saves.join("first"), false).unwrap();
        assert!(matches!(import(&dir, &saves.join("first")), Err(WorldError::InUse)));
    }

    #[test]
    fn test_import_zip() {
        let dir = TestDir::new();
        let level_dat = std::fs::read(dir.create_world("source", 0, 0).join(LEVEL_DAT)).unwrap();
        let zip = dir.0.join("My Map.zip");

        create_zip(
            &zip,
            &[
                ("level.dat", &level_dat),
                ("region/r.0.0.mca", b"region"),
                ("session.lock", b"lock"),
            ],
        );
        assert_eq!(import(&dir, &zip).unwrap(), [world("My Map", "Name of source")]);
        let imported = dir.0.join("imported/My Map");
        assert_eq!(list(&imported), ["level.dat", "region"]);
        assert_eq!(std::fs::read(imported.join("region/r.0.0.mca")).unwrap(), b"region");

        create_zip(
            &zip,
            &[
                ("maps/readme.txt", b"readme"),
                ("maps/a/level.dat", &level_dat),
                // Belongs to the world that contains it
                ("maps/a/backup/level.dat", &level_dat),
                ("maps/b/level.dat", &level_dat),
            ],
        );
        assert_eq!(import(&dir, &zip).unwrap(), [world("a", "Name of source"), world("b", "Name of source")]);
        assert_eq!(list(&dir.0.join("imported/a")), ["backup", "level.dat"]);

        create_zip(&zip, &[("readme.txt", b"readme")]);
        assert!(matches!(import(&dir, &zip), Err(WorldError::NoWorldsFound(_))));

        create_zip(&zip, &[("bedrock/level.dat", b"not a java world")]);
        assert!(matches!(import(&dir, &zip), Err(WorldError::InvalidWorld(_))));

        create_zip(&zip, &[("evil/level.dat", &level_dat), ("evil/../../outside.txt", b"outside")]);
        assert!(matches!(import(&dir, &zip), Err(WorldError::UnsupportedZipEntry(_))));

        let mut writer = ZipWriter::new(File::create(&zip).unwrap());
        writer.start_file("link/level.dat", SimpleFileOptions::default()).unwrap();
        writer.write_all(&level_dat).unwrap();
        writer.add_symlink("link/data", "/etc", SimpleFileOptions::default()).unwrap();
        writer.finish().unwrap();
        assert!(matches!(import(&dir, &zip), Err(WorldError::UnsupportedZipEntry(_))));

        assert_eq!(list(&dir.0.join("imported")), ["My Map", "a", "b"]);
    }

    #[test]
    fn test_import_backup() {
        let dir = TestDir::new();
        let source = dir.create_world("my.world", 0, 0);
        std::fs::create_dir_all(source.join("dimensions/empty")).unwrap();
        std::fs::write(source.join("dimensions/r.0.0.mca"), b"region").unwrap();
        let folder = SafePath::new("my.world").unwrap();
        let backup = create_backup(&source, &folder, &dir.0.join("backups"), &ModalAction::default()).unwrap();

        assert_eq!(import(&dir, &backup).unwrap(), [world("my.world", "Name of my.world")]);
        let imported = dir.0.join("imported/my.world");
        assert_eq!(list(&imported), ["dimensions", "level.dat"]);
        assert_eq!(list(&imported.join("dimensions")), ["empty", "r.0.0.mca"]);
    }
}
