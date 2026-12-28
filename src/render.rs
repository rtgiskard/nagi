use smithay::{
    backend::renderer::{
        damage::{OutputDamageTracker, RenderOutputResult},
        element::{
            Kind,
            memory::MemoryRenderBufferRenderElement,
            render_elements,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
        gles::{GlesRenderer, GlesTarget},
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
    for item in scene.render_candidates() {
        crate::scene::trees(item.window, item.origin, scale, |surface, origin| {
            elements.extend(render_elements_from_surface_tree::<_, FrameElement>(
                renderer,
                surface,
                origin,
                scale,
                1.0,
                Kind::Unspecified,
            ));
            None::<()>
        });
    }
}

pub fn compose<'a>(
    output: &Output,
    scene: &mut crate::scene::Scene,
    renderer: &mut GlesRenderer,
    framebuffer: &mut GlesTarget<'_>,
    buffer_age: usize,
    damage_tracker: &'a mut OutputDamageTracker,
    elements: &mut Vec<FrameElement>,
) -> crate::Result<RenderOutputResult<'a>> {
    append_scene(output, scene, renderer, elements);
    let result =
        damage_tracker.render_output(renderer, framebuffer, buffer_age, elements, BACKGROUND);
    elements.clear();
    Ok(result?)
}
