use super::Capture;
use crate::{output::OutputId, scene::Scene, state::Nagi, window::WindowId};
use smithay::{
    desktop::Window,
    output::{Output, WeakOutput},
    reexports::wayland_server::DisplayHandle,
    utils::{Physical, Size},
    wayland::{
        compositor::{SurfaceAttributes, with_states},
        foreign_toplevel_list::{
            ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
            ForeignToplevelWeakHandle,
        },
        image_capture_source::{
            ImageCaptureSource, ToplevelCaptureSourceHandler, ToplevelCaptureSourceState,
        },
        shell::xdg::{ToplevelSurface, XdgToplevelSurfaceData},
    },
};
use std::collections::HashMap;

pub(super) struct Toplevels {
    list: ForeignToplevelListState,
    sources: ToplevelCaptureSourceState,
    handles: HashMap<WindowId, ForeignToplevelHandle>,
}

impl Toplevels {
    pub(super) fn new(display: &DisplayHandle) -> Self {
        Self {
            list: ForeignToplevelListState::new::<Nagi>(display),
            sources: ToplevelCaptureSourceState::new::<Nagi>(display),
            handles: HashMap::new(),
        }
    }
}

impl ForeignToplevelListHandler for Nagi {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.capture.toplevels.list
    }
}

impl ToplevelCaptureSourceHandler for Nagi {
    fn toplevel_capture_source_state(&mut self) -> &mut ToplevelCaptureSourceState {
        &mut self.capture.toplevels.sources
    }

    fn toplevel_source_created(
        &mut self,
        source: ImageCaptureSource,
        handle: ForeignToplevelHandle,
    ) {
        // A window ID survives a null-buffer unmap; the right to sample that
        // particular mapping must not. The foreign handle names the mapping.
        source.user_data().insert_if_missing(|| handle.downgrade());
    }
}

pub(super) fn size(scene: &Scene, id: WindowId, output: &Output) -> Size<i32, Physical> {
    scene
        .windows
        .projected_window(id)
        .geometry
        .visual_at(
            Default::default(),
            output.current_scale().fractional_scale(),
        )
        .size
}

pub(super) fn resolve(
    scene: &Scene,
    source: &ImageCaptureSource,
) -> Option<(Output, Option<WindowId>, Size<i32, Physical>)> {
    if let Some(output) = source.user_data().get::<WeakOutput>() {
        let output = output.upgrade()?;
        let size = output.current_mode()?.size;
        return Some((output, None, size));
    }
    let handle = source
        .user_data()
        .get::<ForeignToplevelWeakHandle>()?
        .upgrade()?;
    if handle.is_closed() {
        return None;
    }
    let id = *handle.user_data().get::<WindowId>()?;
    let owner = scene.layout.output_for_window(id)?;
    let output = scene
        .outputs()
        .find(|output| scene.output_id(output) == Some(owner))?;
    let size = size(scene, id, output);
    (size.w > 0 && size.h > 0).then_some((output.clone(), Some(id), size))
}

fn metadata<T>(surface: &ToplevelSurface, read: impl FnOnce(&str, &str) -> T) -> T {
    with_states(surface.wl_surface(), |states| {
        let role = states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .unwrap()
            .lock()
            .unwrap();
        read(
            role.title.as_deref().unwrap_or_default(),
            role.app_id.as_deref().unwrap_or_default(),
        )
    })
}

impl Capture {
    pub(crate) fn window_mapped(&mut self, id: WindowId, surface: &ToplevelSurface) {
        let (title, app_id) = metadata(surface, |title, app_id| {
            (title.to_owned(), app_id.to_owned())
        });
        let handle = self.toplevels.list.new_toplevel::<Nagi>(title, app_id);
        handle.user_data().insert_if_missing(|| id);
        self.toplevels.handles.insert(id, handle);
    }

    pub(in crate::protocol) fn foreign_identifier(&self, id: WindowId) -> String {
        self.toplevels.handles[&id].identifier()
    }

    pub(crate) fn window_unmapped(&mut self, id: WindowId) {
        if let Some(handle) = self.toplevels.handles.remove(&id) {
            self.toplevels.list.remove_toplevel(&handle);
        }
        self.stop_where(|stream| stream.window == Some(id));
    }

    pub(in crate::protocol) fn window_metadata(&self, id: WindowId, surface: &ToplevelSurface) {
        if let Some(handle) = self.toplevels.handles.get(&id) {
            metadata(surface, |title, app_id| {
                handle.send_title(title);
                handle.send_app_id(app_id);
                handle.send_done();
            });
        }
    }

    // Only a client waiting for damage can keep a hidden surface animating.
    // Do not manufacture presentation feedback or change scanout visibility.
    pub(in crate::protocol) fn waiting_windows<'a>(
        &'a self,
        scene: &'a Scene,
        output: &'a Output,
    ) -> impl Iterator<Item = &'a Window> {
        self.pending.keys().filter_map(|session| {
            let stream = &self.streams[session];
            let id = stream.window?;
            (stream.output == *output).then(|| scene.windows.get(id))
        })
    }

    pub(crate) fn callbacks_pending(&self, scene: &Scene, output: &Output) -> bool {
        self.waiting_windows(scene, output).any(|window| {
            let mut pending = false;
            window.with_surfaces(|_, states| {
                pending = pending
                    || !states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .frame_callbacks
                        .is_empty();
            });
            pending
        })
    }
}

impl Nagi {
    pub(crate) fn capture_window_commit(&mut self, id: WindowId, geometry_changed: bool) {
        if geometry_changed {
            self.capture.reconfigure(|stream| {
                if stream.window != Some(id) {
                    return None;
                }
                Some(size(&self.scene, id, &stream.output.upgrade()?))
            });
        }
        // Hidden and fully occluded windows can commit without a desktop redraw.
        let capture = &self.capture;
        if let Some(output) = capture.pending.keys().find_map(|session| {
            let stream = &capture.streams[session];
            (stream.window == Some(id))
                .then(|| stream.output.upgrade())
                .flatten()
        }) {
            self.request_output_frame(&output);
        }
    }

    pub(crate) fn capture_windows_moved(&mut self, destination: &OutputId) {
        if self.capture.streams.is_empty() {
            return;
        }
        let scene = &self.scene;
        let output = scene
            .outputs()
            .find(|o| scene.output_id(o) == Some(destination))
            .expect("transfer destination");
        let moved = |stream: &super::Stream| {
            stream.output != *output
                && stream
                    .window
                    .is_some_and(|id| scene.layout.output_for_window(id) == Some(destination))
        };
        if !self.capture_output_allowed(output) {
            self.capture.stop_where(moved);
            return;
        }
        self.capture.reconfigure(|stream| {
            if !moved(stream) {
                return None;
            }
            stream.output = output.downgrade();
            Some(size(scene, stream.window.unwrap(), output))
        });
    }
}
