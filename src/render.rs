mod blur;
pub(crate) mod capture;
mod cursor;
mod opening;
mod round;
mod shadow;
mod surface;

use crate::config::paint::Paint;
use crate::config::windows::{Shadow, WindowColor};
use crate::scene::WorkspaceCard;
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
    Rounded=round::RoundedSurface,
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

pub(crate) fn finish_elements(
    elements: &mut Vec<FrameElement>,
    states: &mut RenderElementStates,
    blur_scratch: &mut Vec<smithay::utils::Rectangle<i32, smithay::utils::Physical>>,
    has_xray: bool,
) {
    if has_xray {
        blur::mark_sampled(elements, states, blur_scratch);
    }
    finish_windows(elements, states);
    elements.clear();
}

fn background(scene: &crate::scene::Scene, output: &Output) -> [f32; 4] {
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
    visible: impl Fn(Rectangle<i32, Physical>) -> bool,
    mut push: impl FnMut(
        WaylandSurfaceRenderElement<GlesRenderer>,
        &SurfaceData,
        Rectangle<i32, Physical>,
    ),
) -> Option<Rectangle<i32, Physical>> {
    let mut bounds = None;
    crate::scene::visit_tree(root, origin, scale, |surface, states, area, rect| {
        if !visible(area) {
            // A root outside the clip can still cast a shadow into it.
            if surface == root {
                bounds = Some(area);
            }
            return None;
        }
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
    import_tree(
        renderer,
        root,
        origin,
        scale,
        opacity,
        |_| true,
        |element, _, _| {
            elements.push(element.into());
        },
    );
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
    id: impl FnOnce() -> Id,
    area: Rectangle<i32, Physical>,
    radius: f32,
    style: &Shadow,
    opacity: f32,
    scale: f64,
    clip: Option<(Rectangle<i32, Physical>, f32)>,
) -> Option<shadow::Shadow> {
    if !style.enabled || opacity == 0. || style.color.0[3] == 0. {
        return None;
    }
    let [x, y] = style.offset.map(|v| (f64::from(v) * scale).round() as i32);
    shadow::Shadow::new(
        id(),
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

impl WorkspaceCard {
    // Repeated layer surfaces share their Wayland identity, not damage or effect caches.
    fn namespace(self, role: usize) -> usize {
        (self.id.0 as usize).wrapping_mul(4).wrapping_add(role)
    }
}

fn append_panel(
    panel: &crate::scene::Panel,
    layers: &mut blur::Layers,
    renderer: &mut GlesRenderer,
    elements: &mut Vec<FrameElement>,
    scale: f64,
    card: Option<WorkspaceCard>,
) {
    let policy = panel.policy();
    let private = policy.block_out_from_capture;
    panel.trees(scale, |root, origin| {
        let (style, opacity) = panel.tree_style(root);
        let origin = card.map_or(origin, |c| c.origin(origin));
        let area = layers.append_tree(
            renderer,
            elements,
            root,
            origin,
            opacity,
            (&style.background_effect, private, card),
        )?;
        let scale = card.map_or(scale, |c| scale * c.zoom);
        if let Some(shadow) = make_shadow(
            || Id::from(root).namespaced(card.map_or(0, |c| c.namespace(0))),
            area,
            style.corner_radius * scale as f32,
            &style.shadow,
            opacity,
            scale,
            card.map(|c| (c.rect, c.radius)),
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

fn append_workspace_shadows(
    scene: &crate::scene::Scene,
    bounds: Rectangle<i32, Physical>,
    elements: &mut Vec<FrameElement>,
) {
    static SHADOW_ID: LazyLock<Id> = LazyLock::new(Id::new);
    for card in scene.workspace_cards_with_neighbors() {
        // The strip gap is proportional to preview height. Keep the penumbra
        // and displacement in the same proportion at every zoom and output scale.
        let unit = card.rect.size.h as f32 / 1080.;
        let style = shadow::ShadowStyle {
            softness: 40. * unit,
            spread: 10. * unit,
            offset: (0, (10. * unit).round() as i32).into(),
            color: premultiplied(
                WindowColor([0., 0., 0., 80. / 255.]),
                scene.overview.reveal(),
            ),
        };
        let id = SHADOW_ID.namespaced(card.id.0 as usize);
        if let Some(shadow) =
            shadow::Shadow::new(id, card.rect, card.radius, style, Some((bounds, 0.)))
        {
            elements.push(FrameElement::Shadow(shadow));
        }
    }
}

pub(crate) fn append_scene(
    output: &Output,
    scene: &mut crate::scene::Scene,
    renderer: &mut GlesRenderer,
    elements: &mut Vec<FrameElement>,
    locked: bool,
    lock_surface: Option<&smithay::wayland::session_lock::LockSurface>,
) -> ([f32; 4], bool) {
    let (scale, bounds) = scene.render_geometry(output).unwrap_or_else(|| {
        let bounds = output.current_mode().map_or_else(Rectangle::default, |m| {
            Rectangle::from_size(output.current_transform().transform_size(m.size))
        });
        (output.current_scale().fractional_scale(), bounds)
    });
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
        return (background(scene, output), false);
    }
    let background = background(scene, output);
    let mut layers = blur::Layers::new(bounds, scale);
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
        let private = scene.input_popup_private();
        for (root, origin) in scene.input_popup_trees() {
            import_tree(
                renderer,
                root,
                origin,
                scale,
                1.,
                |_| true,
                |element, states, _| {
                    if private || crate::protocol::ime::private_pixels(states) {
                        elements.push(FrameElement::Private(PrivateElement::Surface(
                            element.into(),
                        )));
                    } else {
                        elements.push(element.into());
                    }
                },
            );
        }
    }
    for panel in scene.panels_for(output, true) {
        append_panel(panel, &mut layers, renderer, elements, scale, None);
    }
    let hint = if overview {
        scene.overview.drag.and_then(|drag| {
            let drop = scene.overview_drop(drag.point)?;
            Some((drop.marker?, drop.viewport))
        })
    } else if active {
        scene
            .interactive_drop
            .and_then(|marker| Some((marker, scene.bounds()?.to_f64())))
    } else {
        None
    };
    if let Some((marker, viewport)) = hint {
        static MARKER: LazyLock<Id> = LazyLock::new(Id::new);
        let marker = round::Border::new(
            &MARKER,
            marker.to_physical_precise_round(scale),
            viewport.to_physical_precise_round(scale),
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
    let tabs = scene.layout.options.tab_indicator;
    for item in scene.render_candidates_for(output) {
        append_window(renderer, &item, overview, selection, tabs, elements);
    }
    let mut shadows_pending = overview;
    let mut background_start = None;
    scene.lower_panels(output, |panel| {
        if panel.is_background() {
            background_start.get_or_insert(elements.len());
        }
        // Lower layers belong to each workspace. Explicit backdrop surfaces
        // stay output-sized behind the shadows, including during the zoom.
        if shadows_pending && panel.backdrop() {
            append_workspace_shadows(scene, bounds, elements);
            shadows_pending = false;
        }
        if shadows_pending && !panel.overview_launcher() {
            for card in scene.workspace_cards() {
                append_panel(panel, &mut layers, renderer, elements, scale, Some(card));
            }
        } else {
            append_panel(panel, &mut layers, renderer, elements, scale, None);
        }
    });
    if shadows_pending {
        append_workspace_shadows(scene, bounds, elements);
    }
    let start = background_start.unwrap_or(elements.len());
    let has_xray = layers.finish(elements, start, background);
    (background, has_xray)
}

fn append_tabs(
    item: &crate::scene::Placement<'_>,
    style: crate::config::layout::TabIndicator,
    selection: Option<Paint>,
    elements: &mut Vec<FrameElement>,
) {
    use crate::config::layout::TabPosition::{Left, Right};
    let Some((group, windows)) = item.tabs else {
        return;
    };
    let vertical = matches!(style.position, Left | Right);
    let size = item.bounds.size;
    let (along, across) = if vertical {
        (size.h, size.w)
    } else {
        (size.w, size.h)
    };
    let px = |n: u16| (f64::from(n) * item.scale).round() as i32;
    let available = along.min(px(160));
    if available < 2 || across < 1 {
        return;
    }
    // Keep the selection in the visible range when even one pixel per tab won't fit.
    let count = group.len().min(available as usize);
    let first = group
        .selected
        .saturating_sub(count / 2)
        .min(group.len() - count);
    let n = count as i32;
    let spacing = px(style.spacing).min((available / n) / 2);
    let length = px(style.length)
        .max(1)
        .min((available - (n - 1) * spacing) / n);
    let start = (along - (length * n + spacing * (n - 1))) / 2;
    let thickness = px(style.thickness).clamp(1, across);
    let gap = group.gap;
    let edge = if gap >= thickness {
        -thickness - px(style.offset).min(gap - thickness)
    } else {
        0
    };
    let cross = if matches!(
        style.position,
        Left | crate::config::layout::TabPosition::Top
    ) {
        edge
    } else {
        across - edge - thickness
    };
    let radius = thickness.min(length) as f32 / 2.;
    for i in 0..count {
        let pos = start + i as i32 * (length + spacing);
        let (x, y, w, h) = if vertical {
            (cross, pos, thickness, length)
        } else {
            (pos, cross, length, thickness)
        };
        let rect = Rectangle::new(item.bounds.loc + Point::from((x, y)), (w, h).into());
        if item.clip.is_some_and(|clip| !clip.overlaps(rect)) {
            continue;
        }
        let index = first + i;
        let (window, policy, status) = windows.render_window(group.member(index));
        let Some(toplevel) = window.toplevel() else {
            continue;
        };
        let id = Id::from(toplevel.wl_surface()).namespaced(1);
        let ring = policy.focus_ring;
        let selected = index == group.selected;
        let active = selection.unwrap_or(ring.active);
        let inactive = Paint::Solid(ring.inactive_color);
        let paint = if status.urgent {
            ring.urgent
        } else if selected && item.focused {
            active
        } else {
            inactive
        };
        let opacity = if selected || status.urgent { 1. } else { 0.55 };
        let stroke = |paint| Stroke { width: 0., paint };
        let border = if selected
            && !status.urgent
            && selection.is_none()
            && let Some(t) = item.emphasis
        {
            round::Border::interpolated(
                &id,
                rect,
                item.viewport,
                item.clip,
                radius,
                stroke(inactive),
                stroke(active),
                t,
                opacity,
            )
        } else {
            round::Border::new(
                &id,
                rect,
                item.viewport,
                item.clip,
                radius,
                stroke(paint),
                opacity,
            )
        };
        elements.extend(border.map(FrameElement::Border));
    }
}

fn append_window(
    renderer: &mut GlesRenderer,
    item: &crate::scene::Placement<'_>,
    overview: bool,
    selection: Option<Paint>,
    tabs: Option<crate::config::layout::TabIndicator>,
    elements: &mut Vec<FrameElement>,
) {
    let start = elements.len();
    let scale = item.scale;
    let opacity = item.policy.opacity * if item.dragging { 0.76 } else { 1. };
    let radius = item.corner_radius * scale as f32;
    let clip = item.bounds;
    let selected =
        (overview && item.focused).then(|| selection.unwrap_or(item.policy.focus_ring.active));
    let decoration = |focused| stroke(item.policy, focused, item.urgent, selected, scale as f32);
    let emphasis = item.emphasis.filter(|_| !overview && !item.urgent);
    let (active, inactive) = if emphasis.is_some() {
        (decoration(true), decoration(false))
    } else {
        (decoration(item.focused), None)
    };
    let Some(toplevel) = item.window.toplevel() else {
        return;
    };
    let mut visit = |root: &WlSurface, origin| {
        if root != toplevel.wl_surface() {
            append_tree(renderer, elements, root, origin, scale, opacity);
            return None::<()>;
        }
        if let Some(style) = tabs {
            append_tabs(item, style, selected, elements);
        }
        let blend = emphasis.filter(|_| active != inactive);
        let blended = blend.and_then(|t| {
            round::Border::interpolated(
                &Id::from(root),
                clip,
                item.viewport,
                item.clip,
                radius,
                inactive?,
                active?,
                t,
                opacity,
            )
        });
        if let Some(border) = blended {
            elements.push(FrameElement::Border(border));
        } else {
            let t = blend.unwrap_or(1.);
            let strokes = [(active, opacity * t), (inactive, opacity * (1. - t))];
            for (stroke, opacity) in strokes {
                let Some(stroke) = stroke else { continue };
                if opacity == 0. {
                    continue;
                }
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
                |area| clip.overlaps(area),
                |surface, _, area| {
                    // Only an unmasked surface can expose its buffer to KMS.
                    // Overview uses a different scale from the output.
                    if !overview
                        && radius == 0.
                        && clip.contains_rect(area)
                        && item.clip.is_none_or(|band| band.contains_rect(area))
                    {
                        elements.push(surface.into());
                        return;
                    }
                    elements.push(FrameElement::Rounded(round::RoundedSurface::new(
                        surface, area, clip, radius, scale, item.clip, None,
                    )));
                },
            );
        } else {
            append_tree(renderer, elements, root, origin, scale, opacity);
        }
        let shadow = make_shadow(
            || Id::from(root).namespaced(0),
            clip,
            radius,
            &item.policy.shadow,
            opacity,
            scale,
            item.clip.map(|band| (band, 0.)),
        );
        elements.extend(shadow.map(FrameElement::Shadow));
        None
    };
    if overview {
        visit(toplevel.wl_surface(), item.origin);
    } else {
        crate::scene::trees(item.window, item.origin, scale, visit);
    }
    if let Some((buffer, progress)) = item.opening {
        match buffer.compose(renderer, &elements[start..], item, progress) {
            Ok(opening) => {
                elements.truncate(start);
                elements.extend(opening.map(FrameElement::Opening));
            }
            Err(error) => eprintln!("nagi: failed to composite opening window: {error}"),
        }
    }
}

fn finish_mask(id: &Id, states: &mut RenderElementStates) {
    use smithay::backend::renderer::element::RenderElementPresentationState::Skipped;
    // One covered preview must not suppress callbacks for another visible copy.
    if let Some(state) = states.states.remove(id)
        && state.presentation_state != Skipped
    {
        states
            .states
            .entry(id.unnamespaced())
            .and_modify(|current| current.visible_area += state.visible_area)
            .or_insert(state);
    }
}

#[test]
fn offscreen_card_still_casts_a_shadow_into_the_output() {
    let mut server = crate::protocol::test_support::Server::new();
    server.nagi.scene.layout.options.animation_duration_ms = 0;
    server.nagi.scene.overview.options.zoom = 0.7;
    assert!(server.nagi.set_overview(Some(true)));
    let scene = &mut server.nagi.scene;
    let bounds = Rectangle::from_size(scene.physical_size().unwrap());
    let mut shadows = Vec::new();
    scene.overview.offset_y = 1.11;
    assert!(scene.workspace_cards().next().is_none());
    append_workspace_shadows(scene, bounds, &mut shadows);
    assert!(
        shadows
            .iter()
            .any(|s| s.geometry(1.0.into()).overlaps(bounds))
    );
    shadows.clear();
    scene.overview.offset_y = 1.3;
    append_workspace_shadows(scene, bounds, &mut shadows);
    assert!(shadows.is_empty());
}

#[test]
fn presentation_follows_any_visible_copy() {
    use smithay::backend::renderer::element::{
        RenderElementPresentationState::*, RenderElementState,
    };
    for areas in [[0, 5], [5, 0], [0, 0], [3, 5]] {
        let root = Id::new();
        let mut states = RenderElementStates::default();
        for (i, visible_area) in areas.into_iter().enumerate() {
            let id = root.namespaced(i + 1);
            states.states.insert(
                id.clone(),
                RenderElementState {
                    visible_area,
                    presentation_state: if visible_area == 0 {
                        Skipped
                    } else {
                        Rendering { reason: None }
                    },
                    needs_capture: false,
                },
            );
            finish_mask(&id, &mut states);
        }
        let total = areas.into_iter().sum::<usize>();
        assert_eq!(states.element_was_presented(root.clone()), total != 0);
        assert_eq!(
            states
                .element_render_state(root)
                .map_or(0, |s| s.visible_area),
            total
        );
    }
}

// Resolve mask IDs against the pass that drew them. Only an aggregate
// visible in its parent pass can promote the resulting surface states.
fn finish_windows(elements: &[FrameElement], states: &mut RenderElementStates) {
    for element in elements {
        match element {
            FrameElement::Rounded(masked)
            | FrameElement::Private(PrivateElement::Rounded(masked)) => {
                finish_mask(masked.id(), states);
            }
            FrameElement::Opening(opening) => opening.finish(states),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Stroke, stroke};
    use crate::config::windows::{FocusRing, Shadow, WindowPolicy};

    #[test]
    fn hidden_tab_urgency_changes_only_its_segment_with_the_ring_off() {
        use smithay::backend::renderer::element::Element;
        let mut server = crate::protocol::test_support::Server::new();
        let mut app = server.connect();
        app.editor(&mut server);
        let hidden = server.nagi.scene.layout.focused_window().unwrap();
        app.editor(&mut server);
        let scene = &mut server.nagi.scene;
        let style = crate::config::layout::TabIndicator::default();
        scene.layout.options.tab_indicator = Some(style);
        assert!(scene.layout.consume_or_expel(crate::layout::Step::Prev));
        assert!(
            scene
                .layout
                .set_column_display(Some(crate::layout::ColumnDisplay::Tabbed))
        );
        scene.invalidate_layout();
        let segments = |scene: &mut crate::scene::Scene| {
            let mut elements = Vec::new();
            for item in scene.render_candidates_for(&server.output) {
                super::append_tabs(&item, style, None, &mut elements);
            }
            elements.iter().map(|e| e.id().clone()).collect::<Vec<_>>()
        };
        let before = segments(scene);
        assert_eq!(before.len(), 2);
        assert!(scene.windows.mark_urgent(hidden));
        let after = segments(scene);
        assert_ne!(before[0], after[0]);
        assert_eq!(before[1], after[1]);
    }

    #[test]
    fn returning_keyboard_to_urgent_tab_wakes_the_output() {
        use crate::protocol::test_support::Server;
        use smithay::utils::SERIAL_COUNTER;
        use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
        let mut server = Server::new();
        let mut app = server.connect();
        let mut shell = server.connect();
        app.editor(&mut server);
        app.editor(&mut server);
        let layout = &mut server.nagi.scene.layout;
        layout.options.tab_indicator = Some(Default::default());
        assert!(layout.consume_or_expel(crate::layout::Step::Prev));
        assert!(layout.set_column_display(Some(crate::layout::ColumnDisplay::Tabbed)));
        let id = layout.focused_window().unwrap();
        let (_surface, _panel) = shell.on_demand(&mut server, Layer::Top, "menu");
        let root = server
            .nagi
            .scene
            .panels_for(&server.output, true)
            .next()
            .unwrap()
            .root()
            .clone();
        server.nagi.focus_input_target(
            Some(crate::scene::Target::Layer(root)),
            SERIAL_COUNTER.next_serial(),
        );
        assert_eq!(server.nagi.focused_window(), None);
        assert!(server.nagi.scene.windows.mark_urgent(id));
        server.settle_motion();
        let state = &mut server.nagi;
        state.scene.sync_outputs();
        state
            .scene
            .render_candidates_for(&server.output)
            .for_each(drop);
        state.finish_frame(
            std::time::Instant::now(),
            &server.output,
            &Default::default(),
            None,
        );
        assert!(state.scanout_settled(&server.output));
        assert!(state.focus_window_by_id(id));
        assert!(!state.scene.windows.status(id).urgent);
        assert!(!state.scanout_settled(&server.output));
    }
    #[test]
    fn hidden_style_changes_wake_only_a_visible_changed_segment() {
        use crate::protocol::test_support::Server;
        use std::time::Instant;
        use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;
        let mut server = Server::new();
        let mut app = server.connect();
        server.nagi.scene.windows.rules = crate::config::Config::for_test(
            r##"
            rules { window {
                rule { match title="^red$"; focus-ring { inactive-color "#ff0000"; } }
                rule { match title="^round$"; corner-radius 14; }
            } }
        "##,
        )
        .windows;
        let q = app.queue.handle();
        let root = app
            .bind::<wayland_client::protocol::wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        root.commit();
        app.sync(&mut server);
        root.attach(Some(&app.buffer()), 0, 0);
        root.commit();
        app.sync(&mut server);
        app.editor(&mut server);
        let scene = &mut server.nagi.scene;
        assert!(scene.layout.consume_or_expel(crate::layout::Step::Prev));
        assert!(
            scene
                .layout
                .set_column_display(Some(crate::layout::ColumnDisplay::Tabbed))
        );
        scene.invalidate_layout();
        server.settle_motion();
        for (enabled, title, redraw) in [
            (false, "red", false),
            (true, "plain", true),
            (true, "round", false),
        ] {
            let scene = &mut server.nagi.scene;
            scene.layout.options.tab_indicator = enabled.then(Default::default);
            scene.sync_outputs();
            scene.render_candidates_for(&server.output).for_each(drop);
            server
                .nagi
                .finish_frame(Instant::now(), &server.output, &Default::default(), None);
            assert!(server.nagi.scanout_settled(&server.output));
            top.set_title(title.to_owned());
            app.sync(&mut server);
            assert_eq!(
                !server.nagi.scanout_settled(&server.output),
                redraw,
                "{title}"
            );
        }
    }

    #[test]
    fn tab_segments_follow_the_departing_column_until_a_member_closes() {
        use crate::protocol::test_support::Server;
        let mut server = Server::new();
        let mut app = server.connect();
        let first = app.editor(&mut server);
        let hidden = app.editor(&mut server);
        app.editor(&mut server);
        let run = |server: &mut Server, name, arg| {
            let op = crate::operation::Operation::parse(name, Some(arg), None, None).unwrap();
            assert!(server.nagi.execute_operation(&op).applied());
        };
        run(&mut server, "consume-or-expel", "prev");
        run(&mut server, "set-column-display", "tabbed");
        server.settle_motion();
        let options = &mut server.nagi.scene.layout.options;
        options.tab_indicator = Some(Default::default());
        options.animation_duration_ms = 1000;
        let segments = |server: &mut Server| {
            server
                .nagi
                .scene
                .render_candidates_for(&server.output)
                .filter_map(|item| item.tabs.map(|(group, _)| group.len()))
                .sum::<usize>()
        };
        assert_eq!(segments(&mut server), 2);
        for step in ["next", "prev", "next"] {
            run(&mut server, "focus-workspace", step);
            assert_eq!(segments(&mut server), 2);
        }
        first.attach(None, 0, 0);
        first.commit();
        app.sync(&mut server);
        assert_eq!(segments(&mut server), 2);
        hidden.attach(None, 0, 0);
        hidden.commit();
        app.sync(&mut server);
        assert_eq!(segments(&mut server), 0);
    }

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
