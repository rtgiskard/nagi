pub(crate) mod capture;
use smithay::{
    backend::renderer::{
        element::{
            Kind,
            memory::MemoryRenderBufferRenderElement,
            render_elements,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
        gles::GlesRenderer,
    },
    output::Output,
};

render_elements! {
    pub FrameElement<=GlesRenderer>;
    Surface=WaylandSurfaceRenderElement<GlesRenderer>,
    Default=MemoryRenderBufferRenderElement<GlesRenderer>,
}

pub(crate) const BACKGROUND: [f32; 4] = [0.06, 0.07, 0.12, 1.0];

pub(crate) fn append_scene(
    output: &Output,
    scene: &mut crate::scene::Scene,
    renderer: &mut GlesRenderer,
    elements: &mut Vec<FrameElement>,
) {
    let scale = output.current_scale().fractional_scale();
    let mut append = |surface: &_, origin| {
        elements.extend(render_elements_from_surface_tree::<_, FrameElement>(
            renderer,
            surface,
            origin,
            scale,
            1.0,
            Kind::Unspecified,
        ));
        None::<()>
    };
    if let Some(icon) = scene.drag_icon() {
        append(&icon.surface, icon.origin(scale));
    }
    for item in scene.render_candidates() {
        crate::scene::trees(item.window, item.origin, scale, &mut append);
    }
}
