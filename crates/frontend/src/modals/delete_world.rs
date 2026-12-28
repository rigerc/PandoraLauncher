use bridge::{
    handle::BackendHandle,
    instance::{InstanceID, InstanceWorldSummary},
    message::MessageToBackend,
    modal_action::ModalAction,
    safe_path::SafePath,
};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, WindowExt,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    dialog::Dialog,
    h_flex, v_flex,
};

use crate::{
    entity::{DataEntities, instance::InstanceEntry},
    modals::generic,
};

struct DeleteWorldModalState {
    instance_id: InstanceID,
    world: SafePath,
    title: SharedString,
    warning: SharedString,
    synced_warning: Option<SharedString>,
    backup: bool,
    backend_handle: BackendHandle,
}

impl DeleteWorldModalState {
    fn render(&mut self, dialog: Dialog, cx: &mut Context<Self>) -> Dialog {
        let content = v_flex()
            .gap_3()
            .child(self.warning.clone())
            .when_some(self.synced_warning.clone(), |this, warning| {
                this.child(div().text_color(cx.theme().danger).child(warning))
            })
            .child(
                Checkbox::new("backup")
                    .checked(self.backup)
                    .label(t::instance::worlds::backup_first())
                    .on_click(cx.listener(|this, value, _, cx| {
                        this.backup = *value;
                        cx.notify();
                    })),
            );

        dialog
            .title(self.title.clone())
            // Deleting requires a click, pressing enter isn't enough
            .on_ok(|_, _, _| false)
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
                    .child(Button::new("delete").flex_1().danger().label(t::instance::worlds::delete()).on_click(
                        cx.listener(|this, _, window, cx| {
                            window.close_dialog(cx);
                            this.delete(window, cx);
                        }),
                    )),
            )
    }

    fn delete(&self, window: &mut Window, cx: &mut App) {
        let modal_action = ModalAction::default();
        let error_title: SharedString = t::instance::worlds::delete_error().into();

        if self.backup {
            generic::show_modal(window, cx, self.title.clone(), error_title, modal_action.clone());
        } else {
            generic::show_notification(window, cx, error_title, modal_action.clone());
        }

        self.backend_handle.send(MessageToBackend::DeleteWorld {
            id: self.instance_id,
            world: self.world.clone(),
            backup: self.backup,
            modal_action,
        });
    }
}

pub fn open_delete_world(
    instance: &Entity<InstanceEntry>,
    world: &InstanceWorldSummary,
    data: &DataEntities,
    window: &mut Window,
    cx: &mut App,
) {
    // The saves folder can be shared with other instances through syncing
    let entry = instance.read(cx);
    let instance_id = entry.id;
    let saves_folder = entry.saves_folder().canonicalize().ok();
    let shared_with = data
        .instances
        .read(cx)
        .entries
        .values()
        .map(|other| other.read(cx))
        .filter(|other| {
            other.id != instance_id
                && saves_folder.is_some()
                && other.saves_folder().canonicalize().ok() == saves_folder
        })
        .map(|other| other.name.as_str())
        .collect::<Vec<_>>();
    let synced_warning =
        (!shared_with.is_empty()).then(|| t::instance::worlds::delete_synced_warning(&shared_with.join(", ")).into());

    let state = cx.new(|_| DeleteWorldModalState {
        instance_id,
        world: world.relative_path.clone(),
        title: t::instance::worlds::delete_title(&world.title).into(),
        warning: t::instance::worlds::delete_warning(&world.title, world.relative_path.as_str()).into(),
        synced_warning,
        backup: false,
        backend_handle: data.backend_handle.clone(),
    });

    window.open_dialog(cx, move |dialog, _, cx| cx.update_entity(&state, |state, cx| state.render(dialog, cx)));
}
