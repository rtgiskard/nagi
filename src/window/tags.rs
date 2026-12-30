use std::{rc::Rc, str::FromStr};

use crate::state::Nagi;

// Bindings and mapped windows can share a label across repeated invocations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Tag(Rc<str>);

impl Tag {
    pub(crate) fn is_transparent(&self) -> bool {
        &*self.0 == "transparent"
    }
}

impl std::fmt::Display for Tag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Tag {
    type Err = &'static str;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        if !(1..=128).contains(&name.len())
            || name.trim() != name
            || name.contains(char::is_control)
        {
            return Err(
                "expected a tag of 1–128 bytes without surrounding whitespace or control characters",
            );
        }
        Ok(Self(name.into()))
    }
}

impl serde::Serialize for Tag {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TagAction {
    Add(Tag),
    Remove(Tag),
    Toggle(Tag),
    Clear,
}

impl TagAction {
    pub(crate) fn parse(operation: &str, name: Option<&str>) -> Option<Self> {
        Some(match operation {
            "add" => Self::Add(name?.parse().ok()?),
            "remove" => Self::Remove(name?.parse().ok()?),
            "toggle" => Self::Toggle(name?.parse().ok()?),
            "clear" if name.is_none() => Self::Clear,
            _ => return None,
        })
    }

    fn apply(self, tags: &mut Vec<Tag>) -> bool {
        let (name, enable) = match self {
            Self::Clear => {
                let changed = !tags.is_empty();
                tags.clear();
                return changed;
            }
            Self::Add(name) => (name, Some(true)),
            Self::Remove(name) => (name, Some(false)),
            Self::Toggle(name) => (name, None),
        };
        let position = tags.iter().position(|tag| tag == &name);
        if enable == Some(position.is_some()) {
            return false;
        }
        if let Some(i) = position {
            tags.remove(i);
        } else {
            // Bound both per-window storage and the cost of matching a rule.
            if tags.len() == 64 {
                return false;
            }
            tags.push(name);
        }
        true
    }
}

impl Nagi {
    pub(crate) fn change_tags(&mut self, action: TagAction) -> bool {
        let Some(id) = self.scene.layout.focused_window() else {
            return false;
        };
        let floating = self.scene.layout.is_floating(id);
        let changed = {
            let state = self.scene.windows.windows.get_mut(&id).unwrap();
            action.apply(&mut state.tags)
        };
        if !changed {
            return false;
        }
        let policy_changed = self.scene.windows.refresh_policy(id, floating);
        self.desktop_changed();
        if policy_changed {
            self.invalidate_scene();
            self.request_redraw();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_tag_set_allows_removal_and_reuse_without_evicting_other_labels() {
        let mut tags = Vec::new();
        for i in 0..64 {
            assert!(TagAction::Add(i.to_string().parse().unwrap()).apply(&mut tags));
        }
        let first = "0".parse::<Tag>().unwrap();
        let extra = "extra".parse::<Tag>().unwrap();
        assert!(!TagAction::Toggle(extra.clone()).apply(&mut tags));
        assert!(TagAction::Toggle(first.clone()).apply(&mut tags));
        assert!(!TagAction::Remove(first).apply(&mut tags));
        assert!(TagAction::Add(extra.clone()).apply(&mut tags));
        assert!(!TagAction::Add(extra).apply(&mut tags));
        assert_eq!(tags[0], "1".parse().unwrap());
        assert!(TagAction::Clear.apply(&mut tags));
        assert!(!TagAction::Clear.apply(&mut tags));
    }
}
