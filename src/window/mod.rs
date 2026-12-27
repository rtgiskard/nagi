mod lifecycle;
use std::collections::HashMap;

use smithay::reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WindowId(u64);

#[cfg(test)]
impl WindowId {
    pub(crate) const fn from_raw(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Clone)]
pub struct WindowState {
    pub id: WindowId,
    pub surface: WlSurface,
}

#[derive(Default)]
pub struct WindowRegistry {
    next_id: u64,
    focused: Option<WindowId>,
    windows: HashMap<WindowId, WindowState>,
}

impl WindowRegistry {
    pub fn insert(&mut self, surface: WlSurface) -> WindowId {
        self.next_id = self.next_id.saturating_add(1);
        let id = WindowId(self.next_id);
        self.windows.insert(id, WindowState { id, surface });
        id
    }

    pub fn remove(&mut self, id: WindowId) -> Option<WindowState> {
        if self.focused == Some(id) {
            self.focused = None;
        }
        self.windows.remove(&id)
    }

    pub fn contains(&self, id: WindowId) -> bool {
        self.windows.contains_key(&id)
    }

    pub fn get(&self, id: WindowId) -> Option<&WindowState> {
        self.windows.get(&id)
    }

    pub fn id_for_surface(&self, surface: &WlSurface) -> Option<WindowId> {
        self.windows
            .values()
            .find(|window| window.surface.id() == surface.id())
            .map(|window| window.id)
    }

    pub fn surface(&self, id: WindowId) -> Option<WlSurface> {
        self.get(id).map(|window| window.surface.clone())
    }

    pub fn ids(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.windows.keys().copied()
    }

    pub fn focused(&self) -> Option<WindowId> {
        self.focused
    }

    pub fn set_focused(&mut self, id: Option<WindowId>) {
        self.focused = id.filter(|id| self.contains(*id));
    }
}

#[cfg(test)]
mod tests {
    use super::WindowId;

    #[test]
    fn ids_are_orderable_and_copyable() {
        let first = WindowId::from_raw(1);
        let second = WindowId::from_raw(2);
        assert!(first < second);
        assert_eq!(first, first);
    }
}
