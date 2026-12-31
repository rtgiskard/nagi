mod blur;
pub(crate) mod capture;
mod cursor;
mod round;
mod shadow;
mod surface;

use crate::config::paint::Paint;
pub(crate) use blur::init_blur_shader;
pub(crate) use cursor::PhysicalCursorElement;
pub(crate) use round::init_round_shaders;
pub(crate) use shadow::init_shadow_shaders;
use smithay::{
    backend::renderer::{
        Color32F,
        element::{
            Element, Id, Kind, RenderElementStates, render_elements,
            surface::WaylandSurfaceRenderElement,
        },
        gles::GlesRenderer,
    },
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Physical, Point, Rectangle},
    wayland::compositor::SurfaceData,
};
use std::sync::LazyLock;

fn premultiplied(color: crate::config::windows::WindowColor, opacity: f32) -> Color32F {
    let [r, g, b, a] = color.0;
    let alpha = a * opacity;
    Color32F::new(r * alpha, g * alpha, b * alpha, alpha)
}

#[derive(Debug, PartialEq, Clone, Copy)]
struct Stroke {
    width: f32,
    paint: Paint,
}

fn stroke(
    policy: &crate::config::windows::WindowPolicy,
    focused: bool,
    urgent: bool,
    selection: Option<Paint>,
    scale: f32,
) -> Option<Stroke> {
    let ring = &policy.focus_ring;
    let border = &policy.border;
    let (width, paint) = if let Some(paint) = selection {
        // Selection remains legible even with desktop decorations disabled.
        ((ring.width * scale).max(2.), paint)
    } else if ring.enabled && (focused || urgent) {
        (
            ring.width * scale,
            if urgent { ring.urgent } else { ring.active },
        )
    } else if border.enabled {
        (
            border.width * scale,
            if focused {
                border.active
            } else {
                border.inactive
            },
        )
    } else {
        return None;
    };
    (width > 0.).then_some(Stroke { width, paint })
}

pub(crate) use surface::init_crop_shader;

render_elements! {
    pub(crate) FrameElement<=GlesRenderer>;
    Surface=surface::Surface,
    Rounded = round::RoundedSurface,
    Border = round::Border,
    Shadow = shadow::Shadow,
    Blur = blur::Blur,
    Default=PhysicalCursorElement,
}

// Feedback and frame callbacks look up wl_surface IDs, not the mask-specific
// IDs used during composition. Reuse the renderer's final state map.
pub(crate) fn finish_elements(elements: &mut Vec<FrameElement>, states: &mut RenderElementStates) {
    for element in elements.iter() {
        if let FrameElement::Rounded(masked) = element
            && let Some(state) = states.states.remove(masked.id())
        {
            states.states.insert(masked.id().unnamespaced(), state);
        }
    }
    elements.clear();
}

pub(crate) fn background(scene: &crate::scene::Scene, output: &Output) -> [f32; 4] {
    if scene.fullscreen_for(output) {
        [0., 0., 0., 1.]
    } else {
        [32. / 255., 34. / 255., 40. / 255., 1.]
    }
}

// Import in hit-test order, directly into the frame. Smithay needs the
// unrounded origin; masks and effects need the final shared pixel edges.
fn import_tree(
    renderer: &mut GlesRenderer,
    root: &WlSurface,
    origin: Point<i32, Physical>,
    scale: f64,
    opacity: f32,
    mut push: impl FnMut(
        WaylandSurfaceRenderElement<GlesRenderer>,
        &SurfaceData,
        Rectangle<i32, Physical>,
    ),
) {
    crate::scene::visit_tree(root, origin, scale, |surface, states, area, rect| {
        match WaylandSurfaceRenderElement::from_surface(
            renderer,
            surface,
            states,
            rect.loc,
            opacity,
            Kind::Unspecified,
        ) {
            Ok(Some(element)) => push(element, states, area),
            Ok(None) => {}
            Err(error) => eprintln!("nagi: failed to import surface: {error}"),
        }
        None::<()>
    });
}

fn append_tree(
    renderer: &mut GlesRenderer,
    elements: &mut Vec<FrameElement>,
    root: &WlSurface,
    origin: Point<i32, Physical>,
    scale: f64,
    opacity: f32,
) {
    import_tree(renderer, root, origin, scale, opacity, |element, _, _| {
        elements.push(element.into());
    });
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
    let mut layers = blur::Layers::new(output, scale);
    let active = scene.is_active_output(output);
    let overview = active && scene.overview.visible();
    if active {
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
        if !overview && let Some((root, origin)) = scene.input_popup_tree() {
            append_tree(renderer, elements, root, origin, scale, 1.0);
        }
    }
    for panel in scene.panels_for(output, true) {
        panel.trees(scale, |root, origin| {
            layers.append_tree(renderer, elements, root, origin);
            None::<()>
        });
    }
    if overview
        && let Some(drag) = scene.overview.drag
        && let Some(drop) = scene.overview_drop(drag.point)
        && let Some(marker) = drop.marker
    {
        static MARKER: LazyLock<Id> = LazyLock::new(Id::new);
        let rect = marker.to_physical_precise_round(scale);
        let viewport = drop.viewport.to_physical_precise_round(scale);
        let marker = round::Border::new(
            &MARKER,
            rect,
            viewport,
            None,
            4. * scale as f32,
            Stroke {
                width: 0.,
                paint: scene.layout.options.insert_hint,
            },
            1.,
        );
        elements.extend(marker.map(FrameElement::Border));
    }
    let selection = scene.overview.options.selection;
    for item in scene.render_candidates_for(output) {
        let scale = item.scale;
        let opacity = item.policy.opacity * if item.dragging { 0.76 } else { 1. };
        let radius = item.policy.corner_radius * scale as f32;
        let clip = item.bounds;
        let selected =
            (overview && item.focused).then(|| selection.unwrap_or(item.policy.focus_ring.active));
        let stroke = stroke(
            item.policy,
            item.focused,
            item.urgent,
            selected,
            scale as f32,
        );
        crate::scene::trees(item.window, item.origin, scale, |root, origin| {
            if root != item.window.toplevel()?.wl_surface() {
                if !overview {
                    append_tree(renderer, elements, root, origin, scale, opacity);
                }
                return None::<()>;
            }
            if let Some(stroke) = stroke {
                let border = round::Border::new(
                    &Id::from(root),
                    clip,
                    item.viewport,
                    item.clip,
                    radius,
                    stroke,
                    opacity,
                );
                elements.extend(border.map(FrameElement::Border));
            }
            if overview || radius > 0. || item.policy.clip_to_geometry {
                import_tree(
                    renderer,
                    root,
                    origin,
                    scale,
                    opacity,
                    |surface, _, area| {
                        elements.push(FrameElement::Rounded(round::RoundedSurface::new(
                            surface, area, clip, radius, scale, item.clip,
                        )));
                    },
                );
            } else {
                append_tree(renderer, elements, root, origin, scale, opacity);
            }
            if item.policy.shadow.enabled {
                let offset = Point::from((
                    (f64::from(item.policy.shadow.offset[0]) * scale).round() as i32,
                    (f64::from(item.policy.shadow.offset[1]) * scale).round() as i32,
                ));
                let shadow = shadow::Shadow::new(
                    Id::from(root).namespaced(0),
                    clip,
                    radius,
                    shadow::ShadowStyle {
                        softness: item.policy.shadow.softness * scale as f32,
                        spread: item.policy.shadow.spread * scale as f32,
                        offset,
                        color: premultiplied(item.policy.shadow.color, opacity),
                    },
                    item.clip,
                );
                elements.extend(shadow.map(FrameElement::Shadow));
            }
            None
        });
    }
    for panel in scene.panels_for(output, false) {
        panel.trees(scale, |root, origin| {
            layers.append_tree(renderer, elements, root, origin);
            None::<()>
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{Stroke, stroke};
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
            assert_eq!(stroke(&p, false, false, None, 1.), None);
            p.border.enabled = true;
            for (focused, urgent, width, paint) in [
                (false, false, p.border.width, p.border.inactive),
                (true, false, p.focus_ring.width, p.focus_ring.active),
                (false, true, p.focus_ring.width, p.focus_ring.urgent),
            ] {
                assert_eq!(
                    stroke(&p, focused, urgent, None, 1.),
                    Some(Stroke { width, paint })
                );
            }
            let paint = p.border.inactive;
            assert_eq!(
                stroke(&p, true, true, Some(paint), 0.5),
                Some(Stroke { width: 2., paint })
            );
        }
    }
}
