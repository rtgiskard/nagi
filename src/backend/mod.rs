mod frame;

use std::time::Instant;

use smithay::{
    backend::{
        egl::EGLDevice,
        renderer::{ImportDma, ImportEgl, gles::GlesRenderer},
        winit::{self, WinitEvent, WinitGraphicsBackend},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::calloop::EventLoop,
    utils::Transform,
};

use crate::state::Nagi;
use frame::WinitFrame;

pub type WinitBackend = WinitGraphicsBackend<GlesRenderer>;

pub fn init(
    event_loop: &mut EventLoop<Nagi>,
    state: &mut Nagi,
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut backend, winit) = winit::init::<GlesRenderer>()?;
    {
        let renderer = backend.renderer();
        let _ = renderer.bind_wl_display(&state.display_handle);
        let formats = renderer.dmabuf_formats();
        let render_node = EGLDevice::device_for_display(renderer.egl_context().display())
            .ok()
            .and_then(|device| device.try_get_render_node().ok().flatten());
        let feedback = render_node.and_then(|node| {
            smithay::wayland::dmabuf::DmabufFeedbackBuilder::new(
                node.dev_id(),
                formats.iter().copied(),
            )
            .build()
            .ok()
        });
        if let Some(feedback) = feedback {
            state
                .dmabuf_state
                .create_global_with_default_feedback::<Nagi>(&state.display_handle, &feedback);
        } else {
            state
                .dmabuf_state
                .create_global::<Nagi>(&state.display_handle, formats.iter().copied());
        }
    }
    let mode = Mode {
        size: backend.window_size(),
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
    let mut frame = WinitFrame::new(&output);
    state.winit_backend = Some(backend);
    state.request_redraw();

    event_loop
        .handle()
        .insert_source(winit, move |event, _, state| match event {
            WinitEvent::Resized { size, .. } => {
                frame.invalidate();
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
            WinitEvent::Redraw => frame.draw(state, &output),
            WinitEvent::CloseRequested => state.loop_signal.stop(),
            _ => {}
        })?;
    Ok(())
}
