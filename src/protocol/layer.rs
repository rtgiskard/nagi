use crate::{
    input::InputTrigger,
    scene::{LayerChange, Target},
    state::Nagi,
};
use smithay::{
    reexports::wayland_server::protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    utils::SERIAL_COUNTER,
    wayland::shell::{
        wlr_layer::{Layer, LayerSurface, WlrLayerShellHandler, WlrLayerShellState},
        xdg::PopupSurface,
    },
};

#[cfg(test)]
mod tests;
impl WlrLayerShellHandler for Nagi {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell
    }

    fn new_layer_surface(
        &mut self,
        surface: LayerSurface,
        requested: Option<WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let output = match requested {
            Some(resource) => self.scene.outputs().find(|o| o.owns(&resource)),
            None => self.scene.output(),
        };
        let Some(output) = output.cloned() else {
            surface.send_close();
            return;
        };
        super::set_tree_scale(surface.wl_surface(), || {
            Some(output.current_scale().fractional_scale())
        });
        self.scene.layers.insert(surface, output, namespace);
    }

    fn layer_destroyed(&mut self, surface: LayerSurface) {
        self.remove_layer(surface.wl_surface());
    }

    fn new_popup(&mut self, parent: LayerSurface, popup: PopupSurface) {
        // xdg_surface.get_popup was issued without a parent. It becomes a
        // member of this tree only at layer_surface.get_popup.
        self.attach_layer_popup(parent.wl_surface(), popup);
    }
}

impl Nagi {
    pub(super) fn layer_tree_changed(&mut self, root: &WlSurface, root_commit: bool) {
        let Some((change, output)) = self.scene.update_layer(root, root_commit) else {
            return;
        };
        match change {
            LayerChange::Initial => {
                self.scene.arrange_layers_for(&output);
            }
            LayerChange::Content => {
                if self.scene.is_active_output(&output) {
                    self.scene.invalidate_surface_input();
                    self.invalidate_pointer();
                }
                self.request_output_redraw(&output);
            }
            LayerChange::Layout | LayerChange::Unmap => {
                if matches!(change, LayerChange::Unmap) {
                    self.retire_layer(root);
                }
                self.layers_changed(&output);
            }
        }
    }

    fn retire_layer(&mut self, root: &WlSurface) {
        if matches!(&self.input_trigger, Some(InputTrigger::Client { target: Target::Layer(layer), .. }) if layer == root)
        {
            self.input_trigger = None;
        }
        self.dismiss_root_popups(root);
    }

    pub(super) fn remove_layer(&mut self, root: &WlSurface) {
        if let Some(output) = self.scene.layers.remove(root) {
            self.retire_layer(root);
            self.layers_changed(&output);
        }
    }

    fn layers_changed(&mut self, output: &smithay::output::Output) {
        let changed = self.scene.arrange_layers_for(output);
        if !self.scene.is_active_output(output) {
            if changed && let Some(id) = self.scene.output_id(output).cloned() {
                self.resize_output(&id);
                self.background_layout_changed(&id);
            } else {
                self.request_output_redraw(output);
            }
            return;
        }
        if changed {
            self.finish_window_drag();
            self.scene.snap_to_target();
            self.resize_layout(None);
            self.active_layout_changed();
        } else {
            self.scene.invalidate_surface_input();
            self.invalidate_pointer();
            self.request_output_redraw(output);
        }
        self.refresh_layer_input();
    }

    pub(crate) fn refresh_layer_input(&mut self) {
        if let Some(InputTrigger::Client {
            target: Target::Layer(root),
            ..
        }) = &self.input_trigger
            && self.scene.layer_input(root).is_none()
        {
            self.input_trigger = None;
        }
        self.refresh_keyboard_root(SERIAL_COUNTER.next_serial());
    }
}
