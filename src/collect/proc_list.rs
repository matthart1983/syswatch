//! The process list of one snapshot.
//!
//! The session keeps hundreds of snapshots, and from one to the next most
//! processes have done nothing at all. Snapshots therefore share the record
//! of a process for as long as nothing in it changes, which keeps a long
//! history cheap on a machine with thousands of processes.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::iter::Map;
use std::slice;
use std::sync::Arc;

use super::ProcTick;

#[derive(Debug, Clone, Default)]
pub struct ProcList(Vec<Arc<ProcTick>>);

type Iter<'a> = Map<slice::Iter<'a, Arc<ProcTick>>, fn(&'a Arc<ProcTick>) -> &'a ProcTick>;
type IterMut<'a> =
    Map<slice::IterMut<'a, Arc<ProcTick>>, fn(&'a mut Arc<ProcTick>) -> &'a mut ProcTick>;

impl ProcList {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> Iter<'_> {
        self.0.iter().map(|p| &**p)
    }

    /// Replace each record that equals the one `before` has for that process
    /// with that very one.
    pub fn share_with(&mut self, before: &ProcList) {
        let known: PidMap<&Arc<ProcTick>> = before.0.iter().map(|p| (p.pid, p)).collect();
        for p in &mut self.0 {
            if let Some(old) = known.get(&p.pid).filter(|old| ***old == *p) {
                *p = Arc::clone(old);
            }
        }
    }

    #[cfg(test)]
    pub fn shares(&self, i: usize, other: &ProcList, j: usize) -> bool {
        Arc::ptr_eq(&self.0[i], &other.0[j])
    }
}

impl std::ops::Index<usize> for ProcList {
    type Output = ProcTick;
    fn index(&self, i: usize) -> &ProcTick {
        &self.0[i]
    }
}

impl From<Vec<ProcTick>> for ProcList {
    fn from(v: Vec<ProcTick>) -> Self {
        v.into_iter().collect()
    }
}

impl FromIterator<ProcTick> for ProcList {
    fn from_iter<I: IntoIterator<Item = ProcTick>>(iter: I) -> Self {
        Self(iter.into_iter().map(Arc::new).collect())
    }
}

impl<'a> IntoIterator for &'a ProcList {
    type Item = &'a ProcTick;
    type IntoIter = Iter<'a>;
    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

/// A record that other snapshots hold too is copied before it is changed.
impl<'a> IntoIterator for &'a mut ProcList {
    type Item = &'a mut ProcTick;
    type IntoIter = IterMut<'a>;
    fn into_iter(self) -> IterMut<'a> {
        self.0.iter_mut().map(Arc::make_mut)
    }
}

impl serde::Serialize for ProcList {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self)
    }
}

impl<'de> serde::Deserialize<'de> for ProcList {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Vec::<ProcTick>::deserialize(d).map(Self::from)
    }
}

/// Hashes process ids and names. The tables look one up for every process of
/// every snapshot on screen, where the standard hasher takes most of the
/// time; its protection against chosen keys matters little for those.
#[derive(Default)]
pub struct QuickHasher(u64);

impl QuickHasher {
    fn add(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for QuickHasher {
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.add(u64::from_le_bytes(word));
        }
    }
    fn write_u8(&mut self, v: u8) {
        self.add(v.into());
    }
    fn write_u32(&mut self, v: u32) {
        self.add(v.into());
    }
    fn finish(&self) -> u64 {
        // The table picks its bucket by the low bits, which a multiplication
        // mixes least.
        self.0.rotate_left(26)
    }
}

pub type QuickMap<K, V> = HashMap<K, V, BuildHasherDefault<QuickHasher>>;
pub type QuickSet<K> = HashSet<K, BuildHasherDefault<QuickHasher>>;
type PidMap<V> = QuickMap<u32, V>;

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, cpu: f32) -> ProcTick {
        ProcTick {
            pid,
            name: format!("p{pid}"),
            cpu_pct: cpu,
            ..Default::default()
        }
    }

    #[test]
    fn only_unchanged_records_are_shared() {
        let a: ProcList = vec![p(1, 0.0), p(2, 5.0)].into();
        // Another order, one changed, one new.
        let mut b: ProcList = vec![p(3, 0.0), p(2, 6.0), p(1, 0.0)].into();
        b.share_with(&a);
        assert!(b.shares(2, &a, 0));
        assert!(!b.shares(1, &a, 1));
        assert_eq!(
            b.iter().map(|p| p.cpu_pct).collect::<Vec<_>>(),
            [0.0, 6.0, 0.0]
        );
    }

    #[test]
    fn a_reused_pid_is_another_process() {
        let a: ProcList = vec![p(1, 0.0)].into();
        let mut b: ProcList = vec![ProcTick {
            name: "other".into(),
            ..p(1, 0.0)
        }]
        .into();
        b.share_with(&a);
        assert_eq!(b[0].name, "other");
    }

    #[test]
    fn changing_a_shared_record_leaves_the_other_snapshot_alone() {
        let a: ProcList = vec![p(1, 0.0)].into();
        let mut b = a.clone();
        for p in &mut b {
            p.cpu_pct = 9.0;
        }
        assert_eq!((a[0].cpu_pct, b[0].cpu_pct), (0.0, 9.0));
    }
}
