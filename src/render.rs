pub(crate) mod capture;
mod cursor;
mod round;
mod shadow;
mod surface;

pub(crate) use cursor::PhysicalCursorElement;
pub(crate) use round::init_round_shaders;
pub(crate) use shadow::init_shadow_shaders;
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
fn premultiplied(color: crate::config::windows::WindowColor, opacity: f32) -> Color32F {
    let [r, g, b, a] = color.0;
    let alpha = a * opacity;
    Color32F::new(r * alpha, g * alpha, b * alpha, alpha)
}

fn focus_ring_color(
    policy: &crate::config::windows::WindowPolicy,
    focused: bool,
    urgent: bool,
) -> crate::config::windows::WindowColor {
    if urgent {
        policy.focus_ring_urgent_color
    } else if focused {
        policy.focus_ring_active_color
    } else {
        policy.focus_ring_inactive_color
    }
}

pub(crate) use surface::init_crop_shader;

render_elements! {
    pub(crate) FrameElement<=GlesRenderer>;
    Surface=surface::Surface,
    Rounded = round::RoundedSurface,
    Border = round::Border,
    Shadow = shadow::Shadow,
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
    locked: bool,
    lock_surface: Option<&smithay::wayland::session_lock::LockSurface>,
) {
    let scale = scene
        .scale_for(output)
        .unwrap_or_else(|| output.current_scale().fractional_scale());
    if locked {
        if let Some(surface) = lock_surface {
            append_tree(
                renderer,
                elements,
                surface.wl_surface(),
                (0, 0).into(),
                scale,
                1.0,
            );
        }
        return;
    }
    if scene.is_primary_output(output) {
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
    }
    for item in scene.render_candidates_for(output) {
        let opacity = item.policy.opacity;
        let radius = item.policy.corner_radius * scale as f32;
        let clip = item.bounds;
        let mut decoration_added = false;
        crate::scene::trees(item.window, item.origin, scale, |root, origin| {
            if radius <= 0.0
                && !item.policy.clip_to_geometry
                && !item.policy.border
                && !(item.policy.focus_ring && item.focused)
                && !item.policy.shadow
            {
                append_tree(renderer, elements, root, origin, scale, opacity);
                return None::<()>;
            }
            let surfaces = render_elements_from_surface_tree::<
                _,
                WaylandSurfaceRenderElement<GlesRenderer>,
            >(renderer, root, origin, scale, opacity, Kind::Unspecified);
            if !decoration_added && let Some(first) = surfaces.first() {
                if item.policy.shadow {
                    let offset = smithay::utils::Point::from((
                        (f64::from(item.policy.shadow_offset[0]) * scale).round() as i32,
                        (f64::from(item.policy.shadow_offset[1]) * scale).round() as i32,
                    ));
                    elements.push(FrameElement::Shadow(shadow::Shadow::new(
                        first.id().clone(),
                        item.decoration_commit,
                        clip,
                        radius,
                        shadow::ShadowStyle {
                            softness: item.policy.shadow_softness * scale as f32,
                            spread: item.policy.shadow_spread * scale as f32,
                            offset,
                            color: premultiplied(item.policy.shadow_color, opacity),
                        },
                    )));
                }
                if item.policy.border && !(item.policy.focus_ring && item.focused) {
                    elements.push(FrameElement::Border(round::Border::new(
                        first.id().clone(),
                        item.decoration_commit,
                        clip,
                        radius,
                        item.policy.border_width * scale as f32,
                        premultiplied(item.policy.border_color, opacity),
                    )));
                }
                if item.policy.focus_ring {
                    let color = focus_ring_color(&item.policy, item.focused, item.urgent);
                    elements.push(FrameElement::Border(round::Border::new(
                        first.id().clone(),
                        item.decoration_commit,
                        clip,
                        radius,
                        item.policy.focus_ring_width * scale as f32,
                        premultiplied(color, opacity),
                    )));
                }
                decoration_added = true;
            }
            elements.extend(surfaces.into_iter().map(|surface| {
                FrameElement::Rounded(round::RoundedSurface::new(surface, clip, radius, scale))
            }));
            None::<()>
        });
    }
    if scene.is_primary_output(output) {
        for panel in scene.panels(false) {
            panel.trees(scale, |root, origin| {
                append_tree(renderer, elements, root, origin, scale, 1.0);
                None::<()>
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::focus_ring_color;
    use crate::config::windows::{WindowColor, WindowPolicy};

    #[test]
    fn focus_ring_uses_active_inactive_and_urgent_colors() {
        let policy = WindowPolicy {
            focus_ring_active_color: WindowColor([0.1, 0.2, 0.3, 1.0]),
            focus_ring_inactive_color: WindowColor([0.4, 0.5, 0.6, 1.0]),
            focus_ring_urgent_color: WindowColor([0.7, 0.8, 0.9, 1.0]),
            ..WindowPolicy::default()
        };
        assert_eq!(
            focus_ring_color(&policy, true, false),
            policy.focus_ring_active_color
        );
        assert_eq!(
            focus_ring_color(&policy, false, false),
            policy.focus_ring_inactive_color
        );
        assert_eq!(
            focus_ring_color(&policy, false, true),
            policy.focus_ring_urgent_color
        );
    }
}
