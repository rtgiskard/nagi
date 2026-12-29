pub(crate) mod capture;
mod cursor;
mod surface;

pub(crate) use cursor::PhysicalCursorElement;
use smithay::{
    backend::renderer::{
        element::{Kind, render_elements, surface::render_elements_from_surface_tree},
        gles::GlesRenderer,
    },
    output::Output,
};
pub(crate) use surface::init_crop_shader;

render_elements! {
    pub(crate) FrameElement<=GlesRenderer>;
    Surface=surface::Surface,
    Default=PhysicalCursorElement,
}

pub(crate) fn background(scene: &crate::scene::Scene) -> [f32; 4] {
    if scene.fullscreen() {
        [0., 0., 0., 1.]
    } else {
        [0.06, 0.07, 0.12, 1.]
    }
}

pub(crate) fn append_scene(
    output: &Output,
    scene: &mut crate::scene::Scene,
    renderer: &mut GlesRenderer,
    elements: &mut Vec<FrameElement>,
) {
    let scale = output.current_scale().fractional_scale();
    let mut append = |surface: &_, origin, opacity| {
        elements.extend(render_elements_from_surface_tree::<_, FrameElement>(
            renderer,
            surface,
            origin,
            scale,
            opacity,
            Kind::Unspecified,
        ));
        None::<()>
    };
    if let Some(icon) = scene.drag_icon() {
        append(&icon.surface, icon.origin(scale), 1.0);
    }
    if let Some((root, origin)) = scene.input_popup_tree() {
        append(root, origin, 1.0);
    }
    for panel in scene.panels(true) {
        panel.trees(scale, |root, origin| append(root, origin, 1.0));
    }
    for item in scene.render_candidates() {
        crate::scene::trees(item.window, item.origin, scale, |root, origin| {
            append(root, origin, item.opacity)
        });
    }
    for panel in scene.panels(false) {
        panel.trees(scale, |root, origin| append(root, origin, 1.0));
    }
}
