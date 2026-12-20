//! Stable slots for the map's marks. A name keeps its slot while it stays in the layout; when the next layout drops it
//! the slot is kept, hidden, so the element can fade out instead of popping, and is reused only once the fade is over
//! (fade in 160 ms, out 120 ms). Pure bookkeeping, tested without a window.

/// Longest a hidden slot waits before another name may take it: the fade-out plus a frame.
const HOLD_MS: i64 = 160;

#[derive(Default, Debug)]
pub struct Slots {
    keys: Vec<String>,
    live: Vec<bool>,
    off_ms: Vec<i64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// For each wanted key, the slot it sits in.
    pub slot_of: Vec<usize>,
    /// Slots that were showing a name the new layout no longer has: they fade out.
    pub dropped: Vec<usize>,
}

impl Slots {
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn assign(&mut self, wanted: &[String], now_ms: i64) -> Plan {
        let mut slot_of = vec![usize::MAX; wanted.len()];
        let mut used = vec![false; self.keys.len()];
        for (i, k) in wanted.iter().enumerate() {
            if let Some(s) = self.keys.iter().position(|e| e == k) {
                if !used[s] {
                    used[s] = true;
                    slot_of[i] = s;
                }
            }
        }
        let mut dropped = Vec::new();
        for (s, was_used) in used.iter().enumerate() {
            if !was_used && self.live[s] {
                self.live[s] = false;
                self.off_ms[s] = now_ms;
                dropped.push(s);
            }
        }
        for i in 0..wanted.len() {
            if slot_of[i] != usize::MAX {
                self.live[slot_of[i]] = true;
                continue;
            }
            let free = (0..self.keys.len()).find(|s| !used[*s] && !self.live[*s] && (self.keys[*s].is_empty() || now_ms - self.off_ms[*s] >= HOLD_MS));
            let s = match free {
                Some(s) => s,
                None => {
                    self.keys.push(String::new());
                    self.live.push(false);
                    self.off_ms.push(0);
                    used.push(false);
                    self.keys.len() - 1
                }
            };
            self.keys[s] = wanted[i].clone();
            self.live[s] = true;
            used[s] = true;
            slot_of[i] = s;
        }
        Plan { slot_of, dropped }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_name_keeps_its_slot_across_layouts() {
        let mut s = Slots::default();
        let a = s.assign(&k(&["x", "y", "z"]), 0);
        assert_eq!(a.slot_of, vec![0, 1, 2]);
        let b = s.assign(&k(&["z", "x", "y"]), 50);
        assert_eq!(b.slot_of, vec![2, 0, 1]);
        assert!(b.dropped.is_empty());
    }

    #[test]
    fn a_dropped_name_fades_in_its_own_slot_and_the_slot_is_not_reused_until_it_is_over() {
        let mut s = Slots::default();
        s.assign(&k(&["x", "y"]), 0);
        let b = s.assign(&k(&["y"]), 100);
        assert_eq!(b.dropped, vec![0]);
        // a new name 50 ms later must not take the fading slot
        let c = s.assign(&k(&["y", "w"]), 150);
        assert_eq!(c.slot_of, vec![1, 2]);
        assert!(c.dropped.is_empty(), "already hidden, not dropped again");
        // after the fade it may
        let d = s.assign(&k(&["y", "w", "v"]), 300);
        assert_eq!(d.slot_of, vec![1, 2, 0]);
    }

    #[test]
    fn a_name_that_returns_mid_fade_takes_its_own_slot_back() {
        let mut s = Slots::default();
        s.assign(&k(&["x"]), 0);
        s.assign(&k(&[]), 10);
        let c = s.assign(&k(&["x"]), 60);
        assert_eq!(c.slot_of, vec![0]);
        assert_eq!(s.len(), 1);
    }
}
