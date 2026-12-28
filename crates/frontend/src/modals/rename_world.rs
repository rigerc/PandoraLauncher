use bridge::{
    handle::BackendHandle,
    instance::{InstanceID, InstanceWorldSummary},
    message::MessageToBackend,
    safe_path::SafePath,
};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, WindowExt,
    button::{Button, ButtonVariants},
    dialog::Dialog,
    h_flex,
    input::{Input, InputEvent, InputState},
};

struct RenameWorldModalState {
    instance_id: InstanceID,
    world: SafePath,
    backend_handle: BackendHandle,
    name_input_state: Entity<InputState>,
    _name_input_subscription: Subscription,
}

impl RenameWorldModalState {
    fn is_valid(&self, cx: &App) -> bool {
        !self.name_input_state.read(cx).value().trim().is_empty()
    }

    fn submit(&self, cx: &App) -> bool {
        if !self.is_valid(cx) {
            return false;
        }
        self.backend_handle.send(MessageToBackend::RenameWorld {
            id: self.instance_id,
            world: self.world.clone(),
            name: self.name_input_state.read(cx).value().trim().into(),
        });
        true
    }

    fn render(&mut self, dialog: Dialog, cx: &mut Context<Self>) -> Dialog {
        let is_valid = self.is_valid(cx);
        let content = crate::labelled(
            t::instance::worlds::name(),
            Input::new(&self.name_input_state).when(!is_valid, |this| this.border_color(cx.theme().danger)),
        );

        let state = cx.entity();
        dialog
            .title(t::instance::worlds::rename())
            .on_ok(move |_, _, cx| state.read(cx).submit(cx))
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
                            .disabled(!is_valid)
                            .label(t::instance::worlds::rename())
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.submit(cx) {
                                    window.close_dialog(cx);
                                }
                            })),
                    ),
            )
    }
}

pub fn open_rename_world(
    instance_id: InstanceID,
    world: &InstanceWorldSummary,
    backend_handle: BackendHandle,
    window: &mut Window,
    cx: &mut App,
) {
    let state = cx.new(|cx| {
        let name_input_state =
            cx.new(|cx| InputState::new(window, cx).default_value(SharedString::from(world.title.clone())));
        let _name_input_subscription = cx.subscribe(&name_input_state, |_, _, _: &InputEvent, cx| cx.notify());

        RenameWorldModalState {
            instance_id,
            world: world.relative_path.clone(),
            backend_handle,
            name_input_state,
            _name_input_subscription,
        }
    });

    let name_input_state = state.read(cx).name_input_state.clone();
    window.open_dialog(cx, move |dialog, _, cx| cx.update_entity(&state, |state, cx| state.render(dialog, cx)));
    name_input_state.update(cx, |input, cx| {
        input.focus(window, cx);
        input.select_all(window, cx);
    });
}
