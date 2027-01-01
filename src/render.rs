mod blur;
pub(crate) mod capture;
mod cursor;
mod opening;
mod round;
mod shadow;
mod surface;

use crate::config::paint::Paint;
use crate::config::windows::Shadow;
pub(crate) use blur::init_blur_shader;
pub(crate) use cursor::PhysicalCursorElement;
pub(crate) use opening::OpeningBuffer;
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
pub(crate) struct Stroke {
    width: f32,
    paint: Paint,
}

pub(crate) fn stroke(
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

// Keep private elements intact for local rendering, but identify the entire
// layer tree (including its effects) before any capture pass samples it.
render_elements! {
    pub(crate) PrivateElement<=GlesRenderer>;
    Surface=surface::Surface,
    Shadow=shadow::Shadow,
    Blur=blur::Blur,
}

render_elements! {
    pub(crate) FrameElement<=GlesRenderer>;
    Surface=surface::Surface,
    Rounded = round::RoundedSurface,
    Opening = opening::OpeningElement,
    Border = round::Border,
    Shadow = shadow::Shadow,
    Blur = blur::Blur,
    Private = PrivateElement,
    Default=PhysicalCursorElement,
}

pub(crate) fn finish_elements(elements: &mut Vec<FrameElement>, states: &mut RenderElementStates) {
    blur::mark_sampled(elements, states);
    WindowRenderPass::finish(elements, states);
    elements.clear();
}

pub(crate) fn background(scene: &crate::scene::Scene, output: &Output) -> [f32; 4] {
    if scene.fullscreen_for(output) {
        [0., 0., 0., 1.]
    } else {
        [32. / 255., 34. / 255., 40. / 255., 1.]
    }
}

// Import in hit-test order. Smithay needs the unrounded origin; masks and
// effects need the final shared pixel edges.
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
) -> Option<Rectangle<i32, Physical>> {
    let mut bounds = None;
    crate::scene::visit_tree(root, origin, scale, |surface, states, area, rect| {
        match WaylandSurfaceRenderElement::from_surface(
            renderer,
            surface,
            states,
            rect.loc,
            opacity,
            Kind::Unspecified,
        ) {
            Ok(Some(element)) => {
                if surface == root {
                    bounds = Some(area);
                }
                push(element, states, area);
            }
            Ok(None) => {}
            Err(error) => eprintln!("nagi: failed to import surface: {error}"),
        }
        None::<()>
    });
    bounds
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

// Import only this mapping's surface trees. The capture target clips popups
// and subsurfaces to xdg window geometry, independent of desktop occlusion.
pub(crate) fn append_window_capture(
    scene: &crate::scene::Scene,
    id: crate::window::WindowId,
    renderer: &mut GlesRenderer,
    elements: &mut Vec<FrameElement>,
    scale: f64,
) {
    let visual = scene
        .windows
        .projected_window(id)
        .geometry
        .visual_at(Point::default(), scale);
    let origin = Point::default() - visual.loc;
    crate::scene::trees(scene.windows.get(id), origin, scale, |root, origin| {
        append_tree(renderer, elements, root, origin, scale, 1.);
        None::<()>
    });
}

fn make_shadow(
    root: &WlSurface,
    area: Rectangle<i32, Physical>,
    radius: f32,
    style: &Shadow,
    opacity: f32,
    scale: f64,
    clip: Option<Rectangle<i32, Physical>>,
) -> Option<shadow::Shadow> {
    if !style.enabled || opacity == 0. || style.color.0[3] == 0. {
        return None;
    }
    let [x, y] = style.offset.map(|v| (f64::from(v) * scale).round() as i32);
    shadow::Shadow::new(
        Id::from(root).namespaced(0),
        area,
        radius,
        shadow::ShadowStyle {
            softness: style.softness * scale as f32,
            spread: style.spread * scale as f32,
            offset: (x, y).into(),
            color: premultiplied(style.color, opacity),
        },
        clip,
    )
}

fn append_panel(
    panel: &crate::scene::Panel,
    layers: &mut blur::Layers<'_>,
    renderer: &mut GlesRenderer,
    elements: &mut Vec<FrameElement>,
    scale: f64,
) {
    let policy = panel.policy();
    let private = policy.block_out_from_capture;
    panel.trees(scale, |root, origin| {
        let (style, opacity) = panel.tree_style(root);
        let area = layers.append_tree(
            renderer,
            elements,
            root,
            origin,
            opacity,
            (&style.background_effect, private),
        )?;
        if let Some(shadow) = make_shadow(
            root,
            area,
            style.corner_radius * scale as f32,
            &style.shadow,
            opacity,
            scale,
            None,
        ) {
            elements.push(if private {
                FrameElement::Private(PrivateElement::Shadow(shadow))
            } else {
                FrameElement::Shadow(shadow)
            });
        }
        None::<()>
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
        if let Some((root, origin)) = scene.input_popup_tree() {
            let private = scene.input_popup_private();
            import_tree(renderer, root, origin, scale, 1., |element, states, _| {
                if private || crate::protocol::ime::private_pixels(states) {
                    elements.push(FrameElement::Private(PrivateElement::Surface(
                        element.into(),
                    )));
                } else {
                    elements.push(element.into());
                }
            });
        }
    }
    for panel in scene.panels_for(output, true) {
        append_panel(panel, &mut layers, renderer, elements, scale);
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
    if active
        && !overview
        && let Some(marker) = scene.interactive_drop
    {
        static INTERACTIVE_MARKER: LazyLock<Id> = LazyLock::new(Id::new);
        let rect = marker.to_physical_precise_round(scale);
        let viewport = scene
            .bounds()
            .map(|bounds| bounds.to_physical_precise_round(scale))
            .unwrap_or_default();
        let marker = round::Border::new(
            &INTERACTIVE_MARKER,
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
    let mut pass = WindowRenderPass::default();
    for item in scene.render_candidates_for(output) {
        pass.render(renderer, &item, overview, selection, elements);
    }
    let mut background_start = None;
    scene.lower_panels(output, |panel| {
        if panel.is_background() {
            background_start.get_or_insert(elements.len());
        }
        append_panel(panel, &mut layers, renderer, elements, scale);
    });
    let start = background_start.unwrap_or(elements.len());
    layers.finish(elements, start, background(scene, output));
}

// Reuse the group's storage between windows, never their client buffers.
#[derive(Default)]
struct WindowRenderPass {
    elements: Vec<FrameElement>,
}

impl WindowRenderPass {
    fn render(
        &mut self,
        renderer: &mut GlesRenderer,
        item: &crate::scene::Placement<'_>,
        overview: bool,
        selection: Option<Paint>,
        frame: &mut Vec<FrameElement>,
    ) {
        let elements = &mut self.elements;
        let scale = item.scale;
        let opacity = item.policy.opacity * if item.dragging { 0.76 } else { 1. };
        let radius = item.policy.corner_radius * scale as f32;
        let clip = item.bounds;
        let selected =
            (overview && item.focused).then(|| selection.unwrap_or(item.policy.focus_ring.active));
        let decoration =
            |focused| stroke(item.policy, focused, item.urgent, selected, scale as f32);
        let emphasis = item.emphasis.filter(|_| !overview && !item.urgent);
        let strokes = emphasis.map_or([(decoration(item.focused), opacity), (None, 0.)], |t| {
            let (active, inactive) = (decoration(true), decoration(false));
            if active == inactive {
                [(active, opacity), (None, 0.)]
            } else {
                [(active, opacity * t), (inactive, opacity * (1. - t))]
            }
        });
        crate::scene::trees(item.window, item.origin, scale, |root, origin| {
            if root != item.window.toplevel()?.wl_surface() {
                if !overview {
                    append_tree(renderer, elements, root, origin, scale, opacity);
                }
                return None::<()>;
            }
            let blended = emphasis.and_then(|t| {
                let active = decoration(true)?;
                let inactive = decoration(false)?;
                (active.width == inactive.width).then(|| {
                    round::Border::interpolated(
                        &Id::from(root),
                        clip,
                        item.viewport,
                        item.clip,
                        radius,
                        inactive,
                        active,
                        t,
                        opacity,
                    )
                })?
            });
            if let Some(border) = blended {
                elements.push(FrameElement::Border(border));
            } else {
                for (stroke, opacity) in strokes {
                    let Some(stroke) = stroke else { continue };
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
            let shadow = make_shadow(
                root,
                clip,
                radius,
                &item.policy.shadow,
                opacity,
                scale,
                item.clip,
            );
            elements.extend(shadow.map(FrameElement::Shadow));
            None
        });
        if let Some((buffer, progress)) = item.opening {
            match buffer.compose(renderer, elements, item, progress) {
                Ok(opening) => {
                    frame.extend(opening.map(FrameElement::Opening));
                    elements.clear();
                    return;
                }
                Err(error) => eprintln!("nagi: failed to composite opening window: {error}"),
            }
        }
        frame.append(elements);
    }

    // Resolve mask IDs against the pass that drew them. Only an aggregate
    // visible in its parent pass can promote the resulting surface states.
    fn finish(elements: &[FrameElement], states: &mut RenderElementStates) {
        for element in elements {
            match element {
                FrameElement::Rounded(masked) => {
                    if let Some(state) = states.states.remove(masked.id()) {
                        states.states.insert(masked.id().unnamespaced(), state);
                    }
                }
                FrameElement::Opening(opening) => opening.finish(states),
                _ => {}
            }
        }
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
