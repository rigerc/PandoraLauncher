use std::path::{Path, PathBuf};

use bridge::{
    handle::BackendHandle,
    instance::InstanceWorldSummary,
    message::{BridgeDataLoadState, MessageToBackend, QuickPlayLaunch},
    modal_action::ModalAction,
    safe_path::SafePath,
    serial::AtomicOptionSerial,
};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, IndexPath, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    h_flex,
    list::{List, ListDelegate, ListItem, ListState},
    menu::{DropdownMenu, PopupMenuItem},
    notification::{Notification, NotificationType},
    spinner::Spinner,
    v_flex,
};
use rustc_hash::FxHashMap;

use crate::{
    entity::{DataEntities, instance::InstanceEntry},
    icon::PandoraIcon,
    interface_config::InterfaceConfig,
    modals, png_render_cache, root,
};

pub struct InstanceWorldsSubpage {
    instance: Entity<InstanceEntry>,
    backend_handle: BackendHandle,
    worlds_state: BridgeDataLoadState,
    worlds_serial: AtomicOptionSerial,
    world_list: Entity<ListState<WorldManagementListDelegate>>,
    _import_task: Option<Task<()>>,
}

impl InstanceWorldsSubpage {
    pub fn new(
        instance_entity: &Entity<InstanceEntry>,
        data: &DataEntities,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let instance = instance_entity.read(cx);
        let worlds_state = instance.worlds_state.clone();
        let worlds = instance.worlds.clone();

        let world_list = cx.new(|cx| {
            cx.observe(&worlds, |list: &mut ListState<WorldManagementListDelegate>, worlds, cx| {
                let worlds = worlds.read(cx).as_ref().map(|worlds| worlds.to_vec());
                list.delegate_mut().set_worlds(worlds, cx);
                cx.notify();
            })
            .detach();

            let mut delegate = WorldManagementListDelegate {
                instance: instance_entity.clone(),
                data: data.clone(),
                loaded: false,
                worlds: Vec::new(),
                searched: Vec::new(),
                search_query: String::new(),
                sizes: FxHashMap::default(),
                size_task: Task::ready(()),
            };
            let worlds = worlds.read(cx).as_ref().map(|worlds| worlds.to_vec());
            delegate.set_worlds(worlds, cx);

            ListState::new(delegate, window, cx).selectable(false).searchable(true)
        });

        cx.observe(instance_entity, |_, _, cx| {
            cx.notify();
        })
        .detach();

        Self {
            instance: instance_entity.clone(),
            backend_handle: data.backend_handle.clone(),
            worlds_state,
            worlds_serial: AtomicOptionSerial::default(),
            world_list,
            _import_task: None,
        }
    }

    fn select_import(&mut self, directories: bool, window: &mut Window, cx: &mut Context<Self>) {
        // Not all platforms are able to select both files and folders at the same time
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: !directories,
            directories,
            multiple: true,
            prompt: Some(t::instance::worlds::import_select().into()),
        });

        let entity = cx.entity();
        self._import_task = Some(window.spawn(cx, async move |cx| {
            let Ok(result) = receiver.await else {
                return;
            };
            _ = cx.update_window_entity(&entity, move |this, window, cx| match result {
                Ok(Some(paths)) => this.import(&paths, window, cx),
                Ok(None) => {},
                Err(error) => {
                    let notification = Notification::new()
                        .autohide(false)
                        .with_type(NotificationType::Error)
                        .title(error.to_string());
                    window.push_notification(notification, cx);
                },
            });
        }));
    }

    fn import(&mut self, paths: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }

        let modal_action = ModalAction::default();
        modals::generic::show_modal(
            window,
            cx,
            t::instance::worlds::import_progress().into(),
            t::instance::worlds::import_error().into(),
            modal_action.clone(),
        );
        self.backend_handle.send(MessageToBackend::ImportWorlds {
            id: self.instance.read(cx).id,
            paths: paths.iter().map(|path| path.as_path().into()).collect(),
            modal_action,
        });
    }
}

impl Render for InstanceWorldsSubpage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.worlds_state.set_observed();
        if self.worlds_state.should_load() {
            let id = self.instance.read(cx).id;
            self.backend_handle
                .send_with_serial(MessageToBackend::RequestLoadWorlds { id }, &self.worlds_serial);
        }

        let page = cx.entity();
        let header = h_flex().gap_3().mb_1().ml_1().child(div().text_lg().child(t::instance::worlds())).child(
            Button::new("import")
                .label(t::instance::worlds::import())
                .success()
                .compact()
                .small()
                .dropdown_menu(move |menu, window, _| {
                    let zip = PopupMenuItem::new(t::instance::worlds::import_from_zip())
                        .icon(PandoraIcon::Archive)
                        .on_click(window.listener_for(&page, |page: &mut Self, _: &ClickEvent, window, cx| {
                            page.select_import(false, window, cx);
                        }));
                    let folder = PopupMenuItem::new(t::instance::worlds::import_from_folder())
                        .icon(PandoraIcon::Folder)
                        .on_click(window.listener_for(&page, |page: &mut Self, _: &ClickEvent, window, cx| {
                            page.select_import(true, window, cx);
                        }));
                    menu.item(zip).item(folder)
                }),
        );

        let bg_opacity = InterfaceConfig::get(cx).bg_opacity();
        let theme = cx.theme();
        v_flex().p_4().size_full().child(header).child(
            v_flex()
                .id("world-list-area")
                .drag_over(|style, _: &ExternalPaths, _, cx| style.bg(cx.theme().accent))
                .on_drop(cx.listener(|page, paths: &ExternalPaths, window, cx| {
                    page.import(paths.paths(), window, cx);
                }))
                .text_base()
                .size_full()
                .border_1()
                .rounded(theme.radius)
                .border_color(theme.border)
                .bg(theme.group_box.opacity(bg_opacity * 0.4))
                .child(List::new(&self.world_list).search_placeholder(t::common::search())),
        )
    }
}

struct WorldSize {
    // Used to determine if the size is outdated
    last_played: i64,
    bytes: u64,
}

pub struct WorldManagementListDelegate {
    instance: Entity<InstanceEntry>,
    data: DataEntities,
    loaded: bool,
    worlds: Vec<InstanceWorldSummary>,
    searched: Vec<InstanceWorldSummary>,
    search_query: String,
    sizes: FxHashMap<SafePath, WorldSize>,
    size_task: Task<()>,
}

impl WorldManagementListDelegate {
    fn set_worlds(&mut self, worlds: Option<Vec<InstanceWorldSummary>>, cx: &mut Context<ListState<Self>>) {
        self.loaded = worlds.is_some();
        self.worlds = worlds.unwrap_or_default();
        self.apply_search();
        self.load_sizes(cx);
    }

    fn apply_search(&mut self) {
        let query = self.search_query.to_lowercase();
        self.searched = self
            .worlds
            .iter()
            .filter(|world| {
                world.title.to_lowercase().contains(&query)
                    || world.relative_path.as_str().to_lowercase().contains(&query)
            })
            .cloned()
            .collect();
    }

    fn load_sizes(&mut self, cx: &mut Context<ListState<Self>>) {
        self.sizes.retain(|path, _| self.worlds.iter().any(|world| &world.relative_path == path));

        let saves_folder = self.instance.read(cx).saves_folder();
        let outdated = self
            .worlds
            .iter()
            .filter(|world| {
                self.sizes
                    .get(&world.relative_path)
                    .is_none_or(|size| size.last_played != world.last_played)
            })
            .map(|world| (world.relative_path.clone(), world.path(&saves_folder), world.last_played))
            .collect::<Vec<_>>();

        // Replacing the task cancels the previous one
        self.size_task = cx.spawn(async move |list, cx| {
            for (relative_path, path, last_played) in outdated {
                let bytes = cx.background_executor().spawn(async move { folder_size(&path) }).await;
                let result = list.update(cx, |list, cx| {
                    list.delegate_mut().sizes.insert(relative_path, WorldSize { last_played, bytes });
                    cx.notify();
                });
                if result.is_err() {
                    return;
                }
            }
        });
    }
}

impl ListDelegate for WorldManagementListDelegate {
    type Item = ListItem;

    fn items_count(&self, _section: usize, _cx: &App) -> usize {
        self.searched.len()
    }

    fn loading(&self, _cx: &App) -> bool {
        !self.loaded
    }

    fn render_loading(&mut self, _window: &mut Window, cx: &mut Context<ListState<Self>>) -> impl IntoElement {
        v_flex()
            .w_full()
            .h_1_2()
            .items_center()
            .justify_center()
            .child(Spinner::new().color(cx.theme().muted_foreground).with_size(px(36.0)))
    }

    fn render_empty(&mut self, _window: &mut Window, cx: &mut Context<ListState<Self>>) -> impl IntoElement {
        let message = if self.worlds.is_empty() {
            t::instance::worlds::empty()
        } else {
            t::common::no_results()
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .text_color(cx.theme().muted_foreground)
            .child(PandoraIcon::Globe)
            .child(message)
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let summary = self.searched.get(ix.row)?.clone();

        let icon = if let Some(png_icon) = summary.png_icon.as_ref() {
            png_render_cache::render(png_icon.clone(), cx)
        } else {
            gpui::img(ImageSource::Resource(Resource::Embedded("images/default_world.png".into())))
        };

        let size = self.sizes.get(&summary.relative_path).map(|size| format_size(size.bytes));
        let details = [summary.version.clone().map(SharedString::from), size]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" - ");

        let muted_foreground = cx.theme().muted_foreground;
        let description = v_flex()
            .flex_1()
            .min_w_0()
            .child(div().truncate().child(SharedString::from(summary.title.clone())))
            .child(
                div()
                    .truncate()
                    .text_color(muted_foreground)
                    .child(SharedString::from(summary.subtitle.clone())),
            )
            .child(div().truncate().text_sm().text_color(muted_foreground).child(details));

        let play_button = Button::new(ix).success().icon(PandoraIcon::Play).on_click({
            let instance = self.instance.clone();
            let data = self.data.clone();
            let target = summary.relative_path.as_str().to_owned();
            move |_, window, cx| {
                let entry = instance.read(cx);
                let (id, name) = (entry.id, entry.name.clone());
                let quick_play = QuickPlayLaunch::Singleplayer(target.clone().into());
                root::start_instance(id, name, Some(quick_play), None, &data, window, cx);
            }
        });

        let menu = Button::new(("world-menu", ix.row))
            .ghost()
            .icon(PandoraIcon::Menu)
            .dropdown_menu_with_anchor(Anchor::TopRight, {
                let instance = self.instance.clone();
                let data = self.data.clone();
                move |menu, _, _| {
                    let open_folder = PopupMenuItem::new(t::instance::worlds::open_folder())
                        .icon(PandoraIcon::FolderOpen)
                        .on_click({
                            let instance = instance.clone();
                            let summary = summary.clone();
                            move |_, window, cx| {
                                let path = summary.path(&instance.read(cx).saves_folder());
                                crate::open_folder(&path, window, cx);
                            }
                        });
                    let rename = PopupMenuItem::new(t::instance::worlds::rename()).icon(PandoraIcon::Type).on_click({
                        let instance = instance.clone();
                        let backend_handle = data.backend_handle.clone();
                        let summary = summary.clone();
                        move |_, window, cx| {
                            let id = instance.read(cx).id;
                            modals::rename_world::open_rename_world(id, &summary, backend_handle.clone(), window, cx);
                        }
                    });
                    let copy = PopupMenuItem::new(t::instance::worlds::copy()).icon(PandoraIcon::Copy).on_click({
                        let instance = instance.clone();
                        let data = data.clone();
                        let summary = summary.clone();
                        move |_, window, cx| {
                            let id = instance.read(cx).id;
                            modals::copy_world::open_copy_world(id, &summary, &data, window, cx);
                        }
                    });
                    let backup =
                        PopupMenuItem::new(t::instance::worlds::backup()).icon(PandoraIcon::Archive).on_click({
                            let instance = instance.clone();
                            let backend_handle = data.backend_handle.clone();
                            let summary = summary.clone();
                            move |_, window, cx| {
                                let modal_action = ModalAction::default();
                                modals::generic::show_modal(
                                    window,
                                    cx,
                                    t::instance::worlds::backup_progress(&summary.title).into(),
                                    t::instance::worlds::backup_error().into(),
                                    modal_action.clone(),
                                );
                                backend_handle.send(MessageToBackend::BackupWorld {
                                    id: instance.read(cx).id,
                                    world: summary.relative_path.clone(),
                                    modal_action,
                                });
                            }
                        });
                    let delete =
                        PopupMenuItem::new(t::instance::worlds::delete()).icon(PandoraIcon::Trash2).on_click({
                            let instance = instance.clone();
                            let data = data.clone();
                            let summary = summary.clone();
                            move |_, window, cx| {
                                modals::delete_world::open_delete_world(&instance, &summary, &data, window, cx);
                            }
                        });
                    menu.item(open_folder).item(rename).item(copy).item(backup).separator().item(delete)
                }
            });

        let item = ListItem::new(ix).p_1().child(
            h_flex()
                .w_full()
                .gap_2()
                .child(div().px_2().child(play_button))
                .child(icon.size_16().min_w_16().min_h_16())
                .child(description)
                .child(div().px_2().child(menu)),
        );

        Some(item)
    }

    fn set_selected_index(&mut self, _ix: Option<IndexPath>, _window: &mut Window, _cx: &mut Context<ListState<Self>>) {
    }

    fn perform_search(&mut self, query: &str, _window: &mut Window, _cx: &mut Context<ListState<Self>>) -> Task<()> {
        self.search_query = query.to_string();
        self.apply_search();

        Task::ready(())
    }
}

fn folder_size(path: &Path) -> u64 {
    let Ok(read_dir) = std::fs::read_dir(path) else {
        return 0;
    };

    let mut size = 0;
    for entry in read_dir.flatten() {
        // Doesn't follow symlinks, so this can't recurse forever
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            size += folder_size(&entry.path());
        } else {
            size += metadata.len();
        }
    }
    size
}

fn format_size(bytes: u64) -> SharedString {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;

    let bytes = bytes as f64;
    if bytes >= GIB {
        format!("{:.1} {}", bytes / GIB, t::common::size::gib()).into()
    } else if bytes >= MIB {
        format!("{:.1} {}", bytes / MIB, t::common::size::mib()).into()
    } else {
        format!("{:.0} {}", (bytes / KIB).ceil(), t::common::size::kib()).into()
    }
}
