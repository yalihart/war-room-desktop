//! Priority lock for alert audio.
//!
//! A failed or missing sound releases the lock immediately, and only if this
//! attempt still owns it. A later, higher-priority tone that took over during
//! the failure is left alone. A 20s safety timer covers a backend that never
//! reports completion. The same sound already playing is not restarted.

use crate::model::{AlertPriority, SOUND_LOCK_MS, SOUND_SILENT};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoundAdmit {
    /// Start playback. `generation` is the owner token.
    Play { generation: u64 },
    /// Do not start. The lock stays with whoever holds it.
    Ignore,
}

#[derive(Clone, Debug)]
struct Owner {
    generation: u64,
    priority: AlertPriority,
    sound_id: String,
    deadline_ms: i64,
}

#[derive(Clone, Debug, Default)]
pub struct SoundGate {
    owner: Option<Owner>,
    next_gen: u64,
}

impl SoundGate {
    pub fn admit(&mut self, sound_id: &str, priority: AlertPriority, now_ms: i64) -> SoundAdmit {
        self.tick(now_ms);
        if sound_id.is_empty() || sound_id == SOUND_SILENT {
            return SoundAdmit::Ignore;
        }
        if let Some(owner) = &self.owner {
            if priority < owner.priority {
                return SoundAdmit::Ignore;
            }
            if sound_id == owner.sound_id {
                if priority > owner.priority {
                    let gen = owner.generation;
                    if let Some(owner) = self.owner.as_mut() {
                        owner.priority = priority;
                        owner.deadline_ms = now_ms.saturating_add(SOUND_LOCK_MS);
                    }
                    let _ = gen;
                }
                return SoundAdmit::Ignore;
            }
        }
        self.next_gen = self.next_gen.saturating_add(1);
        let generation = self.next_gen;
        self.owner = Some(Owner {
            generation,
            priority,
            sound_id: sound_id.to_string(),
            deadline_ms: now_ms.saturating_add(SOUND_LOCK_MS),
        });
        SoundAdmit::Play { generation }
    }

    /// True when a sound of `priority` would be refused because a higher-priority sound holds the lock.
    pub fn outranked(&mut self, priority: AlertPriority, now_ms: i64) -> bool {
        self.tick(now_ms);
        self.owner.as_ref().is_some_and(|o| priority < o.priority)
    }

    /// Playback ended or the file was missing. Clears the lock only when
    /// `generation` is still the owner.
    pub fn release(&mut self, generation: u64) -> bool {
        if self.owner.as_ref().map(|o| o.generation) == Some(generation) {
            self.owner = None;
            true
        } else {
            false
        }
    }

    pub fn tick(&mut self, now_ms: i64) -> bool {
        if self
            .owner
            .as_ref()
            .is_some_and(|o| now_ms >= o.deadline_ms)
        {
            self.owner = None;
            true
        } else {
            false
        }
    }

    pub fn held(&self) -> bool {
        self.owner.is_some()
    }

    pub fn stop(&mut self) {
        self.owner = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_sound_releases_only_its_own_lock() {
        let mut gate = SoundGate::default();
        let SoundAdmit::Play { generation: g1 } =
            gate.admit("redalert", AlertPriority::High, 0)
        else {
            panic!("expected play");
        };
        assert!(gate.release(g1));
        assert!(!gate.held());

        let SoundAdmit::Play { generation: g1 } =
            gate.admit("redalert", AlertPriority::High, 10)
        else {
            panic!("expected play");
        };
        let SoundAdmit::Play { generation: g2 } =
            gate.admit("horn", AlertPriority::Critical, 20)
        else {
            panic!("expected replace");
        };
        assert!(!gate.release(g1));
        assert!(gate.held());
        assert!(gate.release(g2));
        assert!(!gate.held());
    }

    #[test]
    fn lower_priority_and_same_sound_do_not_restart() {
        let mut gate = SoundGate::default();
        assert!(matches!(
            gate.admit("redalert", AlertPriority::High, 0),
            SoundAdmit::Play { .. }
        ));
        assert_eq!(
            gate.admit("soft", AlertPriority::Low, 100),
            SoundAdmit::Ignore
        );
        assert_eq!(
            gate.admit("redalert", AlertPriority::High, 200),
            SoundAdmit::Ignore
        );
        assert!(gate.held());
    }

    #[test]
    fn timeout_releases_so_a_stuck_backend_cannot_wedge() {
        let mut gate = SoundGate::default();
        let _ = gate.admit("redalert", AlertPriority::Critical, 0);
        assert!(!gate.tick(SOUND_LOCK_MS - 1));
        assert!(gate.tick(SOUND_LOCK_MS));
        assert!(!gate.held());
        assert!(matches!(
            gate.admit("message", AlertPriority::Low, SOUND_LOCK_MS),
            SoundAdmit::Play { .. }
        ));
    }

    #[test]
    fn silent_never_takes_the_lock() {
        let mut gate = SoundGate::default();
        assert_eq!(
            gate.admit(SOUND_SILENT, AlertPriority::Critical, 0),
            SoundAdmit::Ignore
        );
        assert!(!gate.held());
    }
}
