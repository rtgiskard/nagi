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
            Kind, render_elements,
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

fn stroke(
    policy: &crate::config::windows::WindowPolicy,
    focused: bool,
    urgent: bool,
) -> Option<(f32, crate::config::windows::WindowColor)> {
    let (width, color) = if policy.focus_ring.enabled && (focused || urgent) {
        (
            policy.focus_ring.width,
            if urgent {
                policy.focus_ring.urgent_color
            } else {
                policy.focus_ring.active_color
            },
        )
    } else if policy.border.enabled {
        (policy.border.width, policy.border.color)
    } else {
        return None;
    };
    (width > 0.).then_some((width, color))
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
        let stroke = stroke(&item.policy, item.focused, item.urgent);
        crate::scene::trees(item.window, item.origin, scale, |root, origin| {
            if root != item.window.toplevel()?.wl_surface() {
                append_tree(renderer, elements, root, origin, scale, opacity);
                return None::<()>;
            }
            let id = || smithay::backend::renderer::element::Id::from(root);
            if let Some((width, color)) = stroke {
                elements.push(FrameElement::Border(round::Border::new(
                    id(),
                    item.decoration_commit,
                    clip,
                    radius,
                    width * scale as f32,
                    premultiplied(color, opacity),
                )));
            }
            if radius > 0. || item.policy.clip_to_geometry {
                let surfaces = render_elements_from_surface_tree::<
                    _,
                    WaylandSurfaceRenderElement<GlesRenderer>,
                >(
                    renderer, root, origin, scale, opacity, Kind::Unspecified
                );
                elements.extend(surfaces.into_iter().map(|surface| {
                    FrameElement::Rounded(round::RoundedSurface::new(surface, clip, radius, scale))
                }));
            } else {
                append_tree(renderer, elements, root, origin, scale, opacity);
            }
            if item.policy.shadow.enabled {
                let offset = smithay::utils::Point::from((
                    (f64::from(item.policy.shadow.offset[0]) * scale).round() as i32,
                    (f64::from(item.policy.shadow.offset[1]) * scale).round() as i32,
                ));
                elements.push(FrameElement::Shadow(shadow::Shadow::new(
                    id(),
                    item.decoration_commit,
                    clip,
                    radius,
                    shadow::ShadowStyle {
                        softness: item.policy.shadow.softness * scale as f32,
                        spread: item.policy.shadow.spread * scale as f32,
                        offset,
                        color: premultiplied(item.policy.shadow.color, opacity),
                    },
                )));
            }
            None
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
    use super::stroke;
    use crate::config::windows::{FocusRing, Shadow, WindowPolicy};

    #[test]
    fn focus_and_urgency_replace_the_border_independently_of_other_effects() {
        for shadow in [false, true] {
            let mut p = WindowPolicy {
                focus_ring: FocusRing {
                    enabled: true,
                    ..Default::default()
                },
                shadow: Shadow {
                    enabled: shadow,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert_eq!(stroke(&p, false, false), None);
            p.border.enabled = true;
            assert_eq!(
                stroke(&p, false, false),
                Some((p.border.width, p.border.color))
            );
            assert_eq!(
                stroke(&p, true, false),
                Some((p.focus_ring.width, p.focus_ring.active_color))
            );
            assert_eq!(
                stroke(&p, false, true),
                Some((p.focus_ring.width, p.focus_ring.urgent_color))
            );
        }
    }
}
