use smithay::{
    input::dnd::{DndAction, Source, SourceMetadata},
    reexports::wayland_server::{
        Resource,
        protocol::wl_data_source::{self, WlDataSource},
    },
    utils::IsAlive,
};
use std::{
    any::Any,
    os::fd::OwnedFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

// Smithay calls WlSurface::drop before applying OfferData::validated. Its
// action check alone doesn't reject accept(NULL). Remember that rejection
// until the next accept or target change; leave before releasing the grab.
pub(super) struct CheckedSource<S> {
    pub source: S,
    pub rejected: Option<Arc<AtomicBool>>,
}

impl<S: Source> IsAlive for CheckedSource<S> {
    fn alive(&self) -> bool {
        self.source.alive()
    }
}

impl<S: Source> Source for CheckedSource<S> {
    fn is_client_local(&self, target: &dyn Any) -> bool {
        self.source.is_client_local(target)
    }

    fn metadata(&self) -> Option<SourceMetadata> {
        self.source.metadata()
    }

    fn accepted(&self, mime_type: Option<String>) {
        if let Some(rejected) = &self.rejected {
            let valid = mime_type.as_ref().is_some_and(|mime| {
                self.source
                    .metadata()
                    .is_some_and(|m| m.mime_types.contains(mime))
            });
            rejected.store(!valid, Ordering::Relaxed);
        }
        if let Some(source) = (&self.source as &dyn Any).downcast_ref::<WlDataSource>() {
            source.target(mime_type);
        }
    }

    fn choose_action(&self, action: DndAction) {
        if let Some(source) = (&self.source as &dyn Any).downcast_ref::<WlDataSource>()
            && source.version() >= wl_data_source::EVT_ACTION_SINCE
        {
            source.choose_action(action);
        }
    }

    fn send(&self, mime: &str, fd: OwnedFd) {
        self.source.send(mime, fd);
    }

    fn drop_performed(&self) {
        self.source.drop_performed();
    }

    fn cancel(&self) {
        self.source.cancel();
    }

    fn finished(&self) {
        self.source.finished();
    }
}
