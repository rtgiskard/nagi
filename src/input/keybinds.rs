use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use crate::operation::Operation;
use smithay::input::keyboard::ModifiersState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Key {
    Symbol(u32),
    WheelUp,
    WheelDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Chord {
    key: Key,
    logo: bool,
    alt: bool,
    ctrl: bool,
    shift: bool,
}

impl Chord {
    pub(crate) fn new(mods: &ModifiersState, key: Key) -> Self {
        Self {
            key,
            logo: mods.logo,
            alt: mods.alt,
            ctrl: mods.ctrl,
            shift: mods.shift,
        }
    }

    pub(crate) fn is_wheel(self) -> bool {
        !matches!(self.key, Key::Symbol(_))
    }

    pub(super) fn wheel(mods: &ModifiersState, down: bool) -> Self {
        Self::new(mods, if down { Key::WheelDown } else { Key::WheelUp })
    }
}

// Commands can only originate in the local configuration, not IPC messages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Program(usize);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BindingAction {
    Operation(Operation),
    Spawn(Program),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub action: BindingAction,
    pub(super) repeat: bool,
    cooldown: Option<usize>,
}

#[cfg(test)]
impl Binding {
    pub fn once(action: Operation) -> Self {
        Self {
            action: BindingAction::Operation(action),
            repeat: false,
            cooldown: None,
        }
    }
}

#[derive(Debug, PartialEq)]
struct Cooldown {
    interval: Duration,
    ready: Option<Instant>,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Keybinds {
    overrides: BTreeMap<Chord, Option<Binding>>,
    programs: Vec<Vec<String>>,
    cooldowns: Vec<Cooldown>,
    pub(super) has_wheel: bool,
    pub(crate) skip_defaults: bool,
}

impl Keybinds {
    pub(crate) fn contains(&self, chord: Chord) -> bool {
        self.overrides.contains_key(&chord)
    }

    pub(crate) fn has_wheel(&self) -> bool {
        self.has_wheel
    }

    pub(crate) fn add_program(&mut self, args: Vec<String>) -> Program {
        let program = Program(self.programs.len());
        self.programs.push(args);
        program
    }

    pub(crate) fn insert(
        &mut self,
        chord: Chord,
        action: Option<BindingAction>,
        repeat: bool,
        cooldown: Duration,
    ) {
        let binding = action.map(|action| {
            let cooldown = (!cooldown.is_zero()).then(|| {
                let index = self.cooldowns.len();
                self.cooldowns.push(Cooldown {
                    interval: cooldown,
                    ready: None,
                });
                index
            });
            Binding {
                action,
                cooldown,
                repeat,
            }
        });
        self.has_wheel |= binding.is_some() && chord.is_wheel();
        self.overrides.insert(chord, binding);
    }

    pub(crate) fn lookup(&self, mods: &ModifiersState, key: u32) -> Option<Option<&Binding>> {
        self.overrides
            .get(&Chord::new(mods, Key::Symbol(key)))
            .map(Option::as_ref)
    }

    pub fn wheel(&self, mods: &ModifiersState, down: bool) -> Option<(Chord, Binding)> {
        if mods.iso_level3_shift || mods.iso_level5_shift {
            return None;
        }
        let chord = Chord::wheel(mods, down);
        self.overrides
            .get(&chord)?
            .clone()
            .map(|binding| (chord, binding))
    }

    pub fn admit(&mut self, binding: &Binding, now: impl FnOnce() -> Instant) -> bool {
        let Some(index) = binding.cooldown else {
            return true;
        };
        let cooldown = &mut self.cooldowns[index];
        let now = now();
        if cooldown.ready.is_some_and(|deadline| deadline > now) {
            return false;
        }
        cooldown.ready = Some(now + cooldown.interval);
        true
    }

    pub fn repeat_at(&self, binding: &Binding, deadline: Instant) -> Instant {
        binding
            .cooldown
            .and_then(|i| self.cooldowns[i].ready)
            .map_or(deadline, |ready| ready.max(deadline))
    }

    pub(crate) fn command(&self, program: Program) -> std::process::Command {
        crate::session::configured_command(&self.programs[program.0])
    }
}
