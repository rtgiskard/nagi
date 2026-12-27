use smithay::{
    backend::renderer::{
        damage::{OutputDamageTracker, RenderOutputResult},
        element::surface::WaylandSurfaceRenderElement,
        gles::{GlesRenderer, GlesTarget},
    },
    desktop::{Space, Window},
    output::Output,
};

pub fn compose<'a>(
    output: &Output,
    space: &Space<Window>,
    renderer: &mut GlesRenderer,
    framebuffer: &mut GlesTarget<'_>,
    buffer_age: usize,
    damage_tracker: &'a mut OutputDamageTracker,
) -> RenderOutputResult<'a> {
    smithay::desktop::space::render_output::<_, WaylandSurfaceRenderElement<GlesRenderer>, _, _>(
        output,
        renderer,
        framebuffer,
        1.0,
        buffer_age,
        [space],
        &[],
        damage_tracker,
        [0.06, 0.07, 0.12, 1.0],
    )
    .expect("render nested output")
}
