use std::sync::Arc;

use bridge::{
    instance::{InstanceID, InstanceWorldSummary},
    message::MessageToBackend,
    modal_action::ModalAction,
    safe_path::SafePath,
};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, WindowExt,
    button::{Button, ButtonVariants},
    dialog::Dialog,
    h_flex,
    input::{Input, InputEvent, InputState},
    select::{Select, SelectEvent, SelectState},
    v_flex,
};

use crate::{
    component::named_dropdown::{DropdownName, NamedDropdownItem, SearchableNamedDropdown},
    entity::DataEntities,
    modals::generic,
};

struct CopyWorldModalState {
    instance_id: InstanceID,
    world: SafePath,
    world_title: SharedString,
    world_version: Option<Arc<str>>,
    data: DataEntities,
    target: Option<InstanceID>,
    target_select_state: Entity<SelectState<SearchableNamedDropdown<InstanceID>>>,
    name_input_state: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

impl CopyWorldModalState {
    fn new(
        instance_id: InstanceID,
        world: &InstanceWorldSummary,
        data: &DataEntities,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let instances = data
            .instances
            .read(cx)
            .entries
            .iter()
            .map(|(id, instance)| NamedDropdownItem {
                name: DropdownName::new(instance.read(cx).name.clone()),
                item: *id,
            })
            .collect();
        let target_select_state = SearchableNamedDropdown::create_and_select(instances, instance_id, window, cx);

        let world_title = SharedString::from(world.title.clone());
        let default_name = default_name(instance_id, instance_id, &world_title);
        let name_input_state = cx.new(|cx| InputState::new(window, cx).default_value(default_name));

        let _subscriptions = [
            cx.subscribe_in(&target_select_state, window, Self::on_target_selected),
            cx.subscribe(&name_input_state, |_, _, _: &InputEvent, cx| cx.notify()),
        ];

        Self {
            instance_id,
            world: world.relative_path.clone(),
            world_title,
            world_version: world.version.clone(),
            data: data.clone(),
            target: Some(instance_id),
            target_select_state,
            name_input_state,
            _subscriptions,
        }
    }

    fn on_target_selected(
        &mut self,
        _state: &Entity<SelectState<SearchableNamedDropdown<InstanceID>>>,
        event: &SelectEvent<SearchableNamedDropdown<InstanceID>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SelectEvent::Confirm(target) = event;
        let old_target = std::mem::replace(&mut self.target, *target).unwrap_or(self.instance_id);

        // Don't replace a name that was entered by the user
        if let Some(target) = *target
            && *self.name_input_state.read(cx).value() == *default_name(self.instance_id, old_target, &self.world_title)
        {
            let name = default_name(self.instance_id, target, &self.world_title);
            self.name_input_state.update(cx, |input, cx| input.set_value(name, window, cx));
        }
        cx.notify();
    }

    fn is_name_valid(&self, cx: &App) -> bool {
        !self.name_input_state.read(cx).value().trim().is_empty()
    }

    fn version_warning(&self, cx: &App) -> Option<SharedString> {
        // The world is already used by the current instance
        let target = self.target.filter(|target| *target != self.instance_id)?;
        let world_version = self.world_version.as_deref()?;
        let target = self.data.instances.read(cx).entries.get(&target)?.read(cx);
        let target_version = target.configuration.minecraft_version.as_str();
        (world_version != target_version)
            .then(|| t::instance::worlds::copy_version_warning(world_version, target_version).into())
    }

    fn submit(&self, window: &mut Window, cx: &mut App) {
        let Some(target) = self.target else {
            return;
        };
        if !self.is_name_valid(cx) {
            return;
        }
        let name = self.name_input_state.read(cx).value().trim().into();

        window.close_dialog(cx);

        let modal_action = ModalAction::default();
        generic::show_modal(
            window,
            cx,
            t::instance::worlds::copy_progress(&self.world_title).into(),
            t::instance::worlds::copy_error().into(),
            modal_action.clone(),
        );
        self.data.backend_handle.send(MessageToBackend::CopyWorld {
            id: self.instance_id,
            world: self.world.clone(),
            target,
            name,
            modal_action,
        });
    }

    fn render(&mut self, dialog: Dialog, cx: &mut Context<Self>) -> Dialog {
        let is_name_valid = self.is_name_valid(cx);
        let content = v_flex()
            .gap_3()
            .child(crate::labelled(
                t::instance::worlds::copy_to(),
                Select::new(&self.target_select_state)
                    .placeholder(t::instance::none_selected())
                    .search_placeholder(t::common::search()),
            ))
            .child(crate::labelled(
                t::instance::worlds::name(),
                Input::new(&self.name_input_state).when(!is_name_valid, |this| this.border_color(cx.theme().danger)),
            ))
            .when_some(self.version_warning(cx), |this, warning| {
                this.child(div().text_color(cx.theme().warning).child(warning))
            });

        let state = cx.entity();
        dialog
            .title(t::instance::worlds::copy())
            // The dialog is already closed by submit
            .on_ok(move |_, window, cx| {
                state.update(cx, |state, cx| state.submit(window, cx));
                false
            })
            .child(content)
            .footer(
                h_flex()
                    .gap_2()
                    .w_full()
                    .child(
                        Button::new("cancel")
                            .flex_1()
                            .label(t::common::cancel())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("ok")
                            .flex_1()
                            .success()
                            .disabled(!is_name_valid || self.target.is_none())
                            .label(t::instance::worlds::copy())
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

fn default_name(instance_id: InstanceID, target: InstanceID, world_title: &SharedString) -> SharedString {
    if target == instance_id {
        t::instance::duplicate::copy_of(world_title).into()
    } else {
        world_title.clone()
    }
}

pub fn open_copy_world(
    instance_id: InstanceID,
    world: &InstanceWorldSummary,
    data: &DataEntities,
    window: &mut Window,
    cx: &mut App,
) {
    let state = cx.new(|cx| CopyWorldModalState::new(instance_id, world, data, window, cx));
    window.open_dialog(cx, move |dialog, _, cx| cx.update_entity(&state, |state, cx| state.render(dialog, cx)));
}
