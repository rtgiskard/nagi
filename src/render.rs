use smithay::{
    backend::renderer::{
        damage::{OutputDamageTracker, RenderOutputResult},
        element::{
            AsRenderElements, memory::MemoryRenderBufferRenderElement, render_elements,
            surface::WaylandSurfaceRenderElement,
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

pub fn compose<'a>(
    output: &Output,
    scene: &mut crate::scene::Scene,
    renderer: &mut GlesRenderer,
    framebuffer: &mut GlesTarget<'_>,
    buffer_age: usize,
    damage_tracker: &'a mut OutputDamageTracker,
    elements: &mut Vec<FrameElement>,
) -> crate::Result<RenderOutputResult<'a>> {
    let scale = output.current_scale().fractional_scale().into();
    for item in scene.render_candidates() {
        elements.extend(item.window.render_elements::<FrameElement>(
            renderer,
            item.origin,
            scale,
            1.0,
        ));
    }
    let result = damage_tracker.render_output(
        renderer,
        framebuffer,
        buffer_age,
        elements,
        [0.06, 0.07, 0.12, 1.0],
    );
    elements.clear();
    Ok(result?)
}
