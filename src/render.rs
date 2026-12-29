pub(crate) mod capture;
mod cursor;
mod round;
mod surface;

pub(crate) use cursor::PhysicalCursorElement;
pub(crate) use round::init_round_shaders;
use smithay::{
    backend::renderer::{
        Color32F,
        element::{
            Element, Kind, render_elements,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
        gles::GlesRenderer,
    },
    output::Output,
};
pub(crate) use surface::init_crop_shader;

render_elements! {
    pub(crate) FrameElement<=GlesRenderer>;
    Surface=surface::Surface,
    Rounded=round::RoundedSurface,
    Border=round::Border,
    Default=PhysicalCursorElement,
}

pub(crate) fn background(scene: &crate::scene::Scene) -> [f32; 4] {
    if scene.fullscreen() {
        [0., 0., 0., 1.]
    } else {
        [0.06, 0.07, 0.12, 1.]
    }
}

fn append_tree(
    renderer: &mut GlesRenderer,
    elements: &mut Vec<FrameElement>,
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    origin: smithay::utils::Point<i32, smithay::utils::Physical>,
    scale: f64,
    opacity: f32,
) {
    elements.extend(render_elements_from_surface_tree::<_, FrameElement>(
        renderer,
        surface,
        origin,
        scale,
        opacity,
        Kind::Unspecified,
    ));
}

pub(crate) fn append_scene(
    output: &Output,
    scene: &mut crate::scene::Scene,
    renderer: &mut GlesRenderer,
    elements: &mut Vec<FrameElement>,
) {
    let scale = output.current_scale().fractional_scale();
    if let Some(icon) = scene.drag_icon() {
        append_tree(
            renderer,
            elements,
            &icon.surface,
            icon.origin(scale),
            scale,
            1.0,
        );
    }
    if let Some((root, origin)) = scene.input_popup_tree() {
        append_tree(renderer, elements, root, origin, scale, 1.0);
    }
    for panel in scene.panels(true) {
        panel.trees(scale, |root, origin| {
            append_tree(renderer, elements, root, origin, scale, 1.0);
            None::<()>
        });
    }
    for item in scene.render_candidates() {
        let opacity = item.policy.opacity;
        let radius = item.policy.corner_radius * scale as f32;
        let clip = item.bounds;
        let mut bordered = false;
        crate::scene::trees(item.window, item.origin, scale, |root, origin| {
            if radius <= 0.0 && !item.policy.clip_to_geometry && !item.policy.border {
                append_tree(renderer, elements, root, origin, scale, opacity);
                return None::<()>;
            }
            let surfaces = render_elements_from_surface_tree::<
                _,
                WaylandSurfaceRenderElement<GlesRenderer>,
            >(renderer, root, origin, scale, opacity, Kind::Unspecified);
            if item.policy.border
                && !bordered
                && let Some(first) = surfaces.first()
            {
                elements.push(FrameElement::Border(round::Border::new(
                    first.id().clone(),
                    item.decoration_commit,
                    clip,
                    radius,
                    2.0,
                    Color32F::new(0.8 * opacity, 0.8 * opacity, 0.85 * opacity, opacity),
                )));
                bordered = true;
            }
            elements.extend(surfaces.into_iter().map(|surface| {
                FrameElement::Rounded(round::RoundedSurface::new(surface, clip, radius, scale))
            }));
            None::<()>
        });
    }
    for panel in scene.panels(false) {
        panel.trees(scale, |root, origin| {
            append_tree(renderer, elements, root, origin, scale, 1.0);
            None::<()>
        });
    }
}
