use smithay::{
    backend::renderer::{
        damage::{OutputDamageTracker, RenderOutputResult},
        element::{
            memory::MemoryRenderBufferRenderElement, render_elements,
            surface::WaylandSurfaceRenderElement,
        },
        gles::{GlesRenderer, GlesTarget},
    },
    desktop::{Space, Window},
    output::Output,
};

render_elements! {
    pub CursorElement<=GlesRenderer>;
    Surface=WaylandSurfaceRenderElement<GlesRenderer>,
    Default=MemoryRenderBufferRenderElement<GlesRenderer>,
}

pub fn compose<'a>(
    output: &Output,
    space: &Space<Window>,
    renderer: &mut GlesRenderer,
    framebuffer: &mut GlesTarget<'_>,
    buffer_age: usize,
    damage_tracker: &'a mut OutputDamageTracker,
    cursor: &[CursorElement],
) -> crate::Result<RenderOutputResult<'a>> {
    Ok(smithay::desktop::space::render_output(
        output,
        renderer,
        framebuffer,
        1.0,
        buffer_age,
        [space],
        cursor,
        damage_tracker,
        [0.06, 0.07, 0.12, 1.0],
    )?)
}
