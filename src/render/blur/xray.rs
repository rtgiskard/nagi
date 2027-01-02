use super::{Area, CommitCounter, Transform};

const XRAY_AREA_LIMIT: i64 = 2;

pub fn budget_allows(used: i64, area: i64, output: i64) -> bool {
    used + area <= XRAY_AREA_LIMIT * output
}

#[derive(Clone, Copy, PartialEq)]
pub struct Key {
    pub(super) commit: CommitCounter,
    pub(super) dst: Area,
    pub(super) transform: Transform,
}

pub fn refresh<E>(
    stored: &mut Option<Key>,
    next: Option<Key>,
    render: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    if next.is_some() && *stored == next {
        return Ok(());
    }
    *stored = None;
    render()?;
    *stored = next;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_bounds_replayed_area() {
        assert!(budget_allows(0, 2, 1));
        assert!(!budget_allows(2, 1, 1));
        assert!(budget_allows(0, 2, 2));
    }
}
