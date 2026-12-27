use std::{cell::RefCell, rc::Rc, time::Instant};

use smithay::{
    backend::{
        egl::EGLDevice,
        renderer::{
            ImportDma, ImportEgl, damage::OutputDamageTracker,
            element::surface::WaylandSurfaceRenderElement, gles::GlesRenderer,
        },
        winit::{self, WinitEvent, WinitGraphicsBackend},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::calloop::EventLoop,
    utils::Transform,
};

use crate::state::{FrameState, Nagi};

pub type WinitBackend = WinitGraphicsBackend<GlesRenderer>;

pub fn init(
    event_loop: &mut EventLoop<Nagi>,
    state: &mut Nagi,
) -> Result<(), Box<dyn std::error::Error>> {
    let (backend, winit) = winit::init::<GlesRenderer>()?;
    let backend = Rc::new(RefCell::new(backend));
    {
        let mut backend_ref = backend.borrow_mut();
        let _ = backend_ref
            .renderer()
            .bind_wl_display(&state.display_handle);
        let formats = backend_ref
            .renderer()
            .dmabuf_formats()
            .into_iter()
            .collect::<Vec<_>>();
        let render_node =
            EGLDevice::device_for_display(backend_ref.renderer().egl_context().display())
                .ok()
                .and_then(|device| device.try_get_render_node().ok().flatten());
        let global = render_node
            .and_then(|node| {
                smithay::wayland::dmabuf::DmabufFeedbackBuilder::new(node.dev_id(), formats.clone())
                    .build()
                    .ok()
            })
            .map(|feedback| {
                state
                    .dmabuf_state
                    .create_global_with_default_feedback::<Nagi>(&state.display_handle, &feedback)
            })
            .unwrap_or_else(|| {
                state
                    .dmabuf_state
                    .create_global::<Nagi>(&state.display_handle, formats)
            });
        state.dmabuf_global = Some(global);
    }
    state.winit_backend = Some(backend.clone());
    let mode = Mode {
        size: backend.borrow().window_size(),
        refresh: 60_000,
    };
    let output = Output::new(
        "winit".to_owned(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Nagi".into(),
            model: "Winit".into(),
        },
    );
    let _global = output.create_global::<Nagi>(&state.display_handle);
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        None,
        Some((0, 0).into()),
    );
    output.set_preferred(mode);
    state.space.map_output(&output, (0, 0));
    if let Some(geometry) = state.space.output_geometry(&output) {
        state.set_viewport(geometry.size.to_f64());
    }
    let mut damage_tracker = OutputDamageTracker::from_output(&output);
    let (redraw_sender, redraw_receiver) = smithay::reexports::calloop::channel::channel();
    state.set_redraw_sender(redraw_sender);

    let redraw_backend = backend.clone();
    let frame_state = state.frame_state.clone();
    event_loop
        .handle()
        .insert_source(redraw_receiver, move |event, _, _| {
            if matches!(event, smithay::reexports::calloop::channel::Event::Msg(()))
                && frame_state.replace(FrameState::Requested) == FrameState::Queued
            {
                redraw_backend.borrow().window().request_redraw();
            }
        })?;
    state.request_redraw();

    event_loop
        .handle()
        .insert_source(winit, move |event, _, state| match event {
            WinitEvent::Resized { size, .. } => {
                if let Some(metrics) = &mut state.benchmark {
                    metrics.record_output_resize((size.w, size.h), Instant::now());
                }
                output.change_current_state(
                    Some(Mode {
                        size,
                        refresh: 60_000,
                    }),
                    None,
                    None,
                    None,
                );
                if let Some(geometry) = state.space.output_geometry(&output) {
                    state.set_viewport(geometry.size.to_f64());
                }
                state.request_redraw();
            }
            WinitEvent::Input(event) => state.process_input_event(event),
            WinitEvent::Redraw => {
                state.frame_state.set(FrameState::Rendering);
                if let Some(metrics) = &mut state.benchmark {
                    metrics.record_redraw();
                }
                let size = backend.borrow().window_size();
                let (submitted, render_states) = {
                    let mut backend = backend.borrow_mut();
                    let render_result = {
                        let (renderer, mut framebuffer) =
                            backend.bind().expect("bind Winit framebuffer");
                        smithay::desktop::space::render_output::<
                            _,
                            WaylandSurfaceRenderElement<GlesRenderer>,
                            _,
                            _,
                        >(
                            &output,
                            renderer,
                            &mut framebuffer,
                            1.0,
                            0,
                            [&state.space],
                            &[],
                            &mut damage_tracker,
                            [0.06, 0.07, 0.12, 1.0],
                        )
                        .expect("render nested output")
                    };
                    let submitted = if let Some(damage) =
                        render_result.damage.filter(|damage| !damage.is_empty())
                    {
                        backend.submit(Some(damage)).expect("submit nested output");
                        true
                    } else {
                        false
                    };
                    (submitted, render_result.states)
                };
                if submitted {
                    state.frame_state.set(FrameState::Submitted);
                    state.update_primary_scanout(&output, &render_states);
                    state.present_frame(&output, &render_states);
                    if let Some(metrics) = &mut state.benchmark {
                        metrics.record_submission(Instant::now());
                        metrics.observe_output_size((size.w, size.h));
                    }
                    state.space.elements().for_each(|window| {
                        window.send_frame(
                            &output,
                            state.start_time.elapsed(),
                            None,
                            smithay::desktop::utils::surface_primary_scanout_output,
                        );
                    });
                }
                state.space.refresh();
                state.popups.cleanup();
                let _ = state.display_handle.flush_clients();
                let needs_redraw = matches!(
                    state.frame_state.get(),
                    FrameState::NeedsRedraw | FrameState::QueuedAfterSubmit
                );
                state.frame_state.set(FrameState::Idle);
                if needs_redraw {
                    state.request_redraw();
                }
            }
            WinitEvent::CloseRequested => state.loop_signal.stop(),
            _ => {}
        })?;
    Ok(())
}
