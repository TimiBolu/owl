use crate::storage_engine::checkpoint::IndexPageBound;
use crate::storage_engine::object_ref::ObjRefHasher;
use crate::storage_engine::ObjRef;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::BuildHasherDefault;
use std::ops::Bound;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

/// The rows that refer to each row of one collection through one field.
pub(crate) type ReferrerMap = HashMap<ObjRef, Postings, BuildHasherDefault<ObjRefHasher>>;

/// A second reading of a reverse reference index, whose keys are a target's
/// eight bytes and then the field: what one field's keys say about one
/// collection, found by the target instead of by searching.
struct FieldMap {
    collection: u16,
    field: Box<[u8]>,
    /// Lookups made of this field while there was no map.
    asked: AtomicUsize,
    built: Built,
}

enum Built {
    NotYet,
    /// It would not have fitted the memory allowed.
    TooLarge,
    Map {
        map: ReferrerMap,
        /// What it was counted as taking, given back when it goes.
        bytes: usize,
        bound: Arc<IndexPageBound>,
    },
}

impl Drop for Built {
    fn drop(&mut self) {
        if let Built::Map { bytes, bound, .. } = self {
            bound.give_back(*bytes);
        }
    }
}

thread_local! {
    static REFERRER_MAPS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    static REFERRER_MAPS_BUILT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Turn the maps off for this thread. For tests and measurements.
#[doc(hidden)]
pub fn set_referrer_maps(enabled: bool) {
    REFERRER_MAPS.with(|current| current.set(enabled));
}

/// How many maps this thread has built. For tests.
#[doc(hidden)]
pub fn referrer_maps_built() -> u64 {
    REFERRER_MAPS_BUILT.with(std::cell::Cell::get)
}

/// The collection a reverse reference key's target is in, its target and
/// its field.
fn referrer_key(key: &[u8]) -> Option<(u16, ObjRef, &[u8])> {
    let (target, field) = key.split_first_chunk::<8>()?;
    let target = ObjRef::new(u64::from_be_bytes(*target));
    Some((target.collection_id(), target, field))
}

pub(crate) trait OrderedIndexBase: Send + Sync {
    fn search_key(&self, key: &[u8]) -> Result<Vec<ObjRef>, String>;
    fn range_entries(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        limit: Option<usize>,
        descending: bool,
    ) -> Result<Vec<(Vec<u8>, Vec<ObjRef>)>, String>;
    /// As `range_entries`, for a caller that takes the first `limit`
    /// postings and may be resuming inside the first key: every posting of
    /// the first key, then entries until those after it hold `limit`
    /// postings. A base that can stop there copies nothing further.
    fn range_entries_from(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        limit: Option<usize>,
        descending: bool,
    ) -> Result<Vec<(Vec<u8>, Vec<ObjRef>)>, String> {
        self.range_entries(start, end, limit, descending)
    }
    fn visit_entries(
        &self,
        visitor: &mut dyn FnMut(&[u8], &[ObjRef]) -> Result<(), String>,
    ) -> Result<(), String>;
    /// Show `visitor` each key in the range, in order, with its postings. A
    /// base that can lend them does so without copying.
    fn visit_range(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        visitor: &mut dyn FnMut(&[u8], &[ObjRef]),
    ) -> Result<(), String> {
        for (key, postings) in self.range_entries(start, end, None, false)? {
            visitor(&key, &postings);
        }
        Ok(())
    }

    /// This base as the pages of a checkpoint, when that is what it is.
    fn file_base(&self) -> Option<&crate::storage_engine::checkpoint::FileIndexBase> {
        None
    }
}

/// The objects filed under one key, in order.
///
/// Most keys of most indexes name one object, and an index holds one of
/// these per key, so the common cases cost nothing beyond the entry itself:
/// one object is held in place, a few in a sorted list. Only a key with
/// many objects, where inserting into a list would mean moving them all,
/// gets a tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Postings {
    #[default]
    Empty,
    One(ObjRef),
    Few(Vec<ObjRef>),
    Many(BTreeSet<ObjRef>),
}

/// Above this many objects a key's postings are kept as a tree.
const POSTINGS_LIST_LIMIT: usize = 64;

pub(crate) enum PostingsIter<'a> {
    List(std::slice::Iter<'a, ObjRef>),
    Tree(std::collections::btree_set::Iter<'a, ObjRef>),
}

impl<'a> Iterator for PostingsIter<'a> {
    type Item = &'a ObjRef;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::List(iter) => iter.next(),
            Self::Tree(iter) => iter.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::List(iter) => iter.size_hint(),
            Self::Tree(iter) => iter.size_hint(),
        }
    }
}

impl DoubleEndedIterator for PostingsIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Self::List(iter) => iter.next_back(),
            Self::Tree(iter) => iter.next_back(),
        }
    }
}

impl Postings {
    pub(crate) fn iter(&self) -> PostingsIter<'_> {
        match self {
            Self::Empty => PostingsIter::List([].iter()),
            Self::One(only) => PostingsIter::List(std::slice::from_ref(only).iter()),
            Self::Few(list) => PostingsIter::List(list.iter()),
            Self::Many(tree) => PostingsIter::Tree(tree.iter()),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Few(list) => list.len(),
            Self::Many(tree) => tree.len(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn contains(&self, value: &ObjRef) -> bool {
        match self {
            Self::Empty => false,
            Self::One(only) => only == value,
            Self::Few(list) => list.binary_search(value).is_ok(),
            Self::Many(tree) => tree.contains(value),
        }
    }

    /// Add an object; false when it was already there.
    pub(crate) fn insert(&mut self, value: ObjRef) -> bool {
        match self {
            Self::Empty => {
                *self = Self::One(value);
                true
            }
            Self::One(only) => {
                let only = *only;
                if only == value {
                    return false;
                }
                *self = Self::Few(if only < value {
                    vec![only, value]
                } else {
                    vec![value, only]
                });
                true
            }
            Self::Few(list) => {
                let Err(position) = list.binary_search(&value) else {
                    return false;
                };
                if list.len() >= POSTINGS_LIST_LIMIT {
                    let mut tree: BTreeSet<ObjRef> = std::mem::take(list).into_iter().collect();
                    tree.insert(value);
                    *self = Self::Many(tree);
                } else {
                    list.insert(position, value);
                }
                true
            }
            Self::Many(tree) => tree.insert(value),
        }
    }

    /// Take an object out; false when it was not there.
    pub(crate) fn remove(&mut self, value: &ObjRef) -> bool {
        match self {
            Self::Empty => false,
            Self::One(only) => {
                if only != value {
                    return false;
                }
                *self = Self::Empty;
                true
            }
            Self::Few(list) => {
                let Ok(position) = list.binary_search(value) else {
                    return false;
                };
                list.remove(position);
                match list.as_slice() {
                    [] => *self = Self::Empty,
                    [only] => *self = Self::One(*only),
                    _ => {}
                }
                true
            }
            Self::Many(tree) => tree.remove(value),
        }
    }
}

impl FromIterator<ObjRef> for Postings {
    fn from_iter<Objects: IntoIterator<Item = ObjRef>>(objects: Objects) -> Self {
        let mut list: Vec<ObjRef> = objects.into_iter().collect();
        list.sort_unstable();
        list.dedup();
        match list.as_slice() {
            [] => Self::Empty,
            [only] => Self::One(*only),
            _ if list.len() > POSTINGS_LIST_LIMIT => Self::Many(list.into_iter().collect()),
            _ => {
                list.shrink_to_fit();
                Self::Few(list)
            }
        }
    }
}

impl<'a> IntoIterator for &'a Postings {
    type Item = &'a ObjRef;
    type IntoIter = PostingsIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl IntoIterator for Postings {
    type Item = ObjRef;
    type IntoIter = std::vec::IntoIter<ObjRef>;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            Self::Empty => Vec::new(),
            Self::One(only) => vec![only],
            Self::Few(list) => list,
            Self::Many(tree) => tree.into_iter().collect(),
        }
        .into_iter()
    }
}

/// Ordered postings index.
///
/// Keys are versioned memcomparable bytes produced by `TypedKey`. A key maps to
/// an ordered set of stable object identities, so non-unique values never
/// overwrite one another. The `u64` methods remain as a compatibility surface
/// for the legacy query layer while it migrates to typed keys.
#[derive(Default)]
pub struct BTreeIndex {
    inner: RwLock<BTreeIndexInner>,
}

/// What the index holds in memory under one key.
#[derive(Default)]
struct Held {
    /// The key's objects. None means the key is gone: whatever the
    /// checkpoint beneath holds under it no longer counts.
    postings: Postings,
    /// Whether this changed since the last checkpoint took what had.
    dirty: bool,
}

impl Held {
    fn clean(postings: Postings) -> Self {
        Self { postings, dirty: false }
    }
}

#[derive(Default)]
struct BTreeIndexInner {
    /// Every key touched since the checkpoint beneath, the ones since
    /// removed among them. Kept in the one map, so that a write goes down
    /// one tree and holds one copy of its key.
    entries: BTreeMap<Vec<u8>, Held>,
    /// How many entries are dirty.
    dirty: usize,
    base: Option<Arc<dyn OrderedIndexBase>>,
    /// Empty for every index but the reverse reference index.
    maps: Vec<FieldMap>,
}

impl BTreeIndexInner {
    /// Keep any map of this key's field in step with a change to it.
    fn map_changed_if_new(maps: &mut [FieldMap], key: &[u8], held: &Held, value: ObjRef) {
        if !maps.is_empty() && !held.postings.contains(&value) {
            Self::map_changed(maps, key, value, true);
        }
    }

    fn map_changed(maps: &mut [FieldMap], key: &[u8], value: ObjRef, added: bool) {
        if maps.is_empty() {
            return;
        }
        let Some((collection, target, field)) = referrer_key(key) else {
            return;
        };
        for held in maps {
            if held.collection != collection || *held.field != *field {
                continue;
            }
            let Built::Map { map, .. } = &mut held.built else {
                continue;
            };
            if added {
                map.entry(target).or_default().insert(value);
            } else if let Some(postings) = map.get_mut(&target) {
                postings.remove(&value);
                if postings.is_empty() {
                    map.remove(&target);
                }
            }
        }
    }

    /// What the index holds between `start` and `end`, the entries in memory
    /// over the checkpoint beneath them.
    fn visit_range(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        visitor: &mut dyn FnMut(&[u8], ObjRef),
    ) -> Result<(), String> {
        // The entries in memory are newer than the checkpoint beneath them:
        // a key held here replaces the checkpointed one, and one held with
        // no objects removes it. The two are walked together, in key order.
        let mut newer = self
            .entries
            .range((start.clone(), end.clone()))
            .peekable();
        if let Some(base) = &self.base {
            base.visit_range(start, end, &mut |key, postings| {
                while let Some((newer_key, newer_held)) =
                    newer.next_if(|(newer_key, _)| newer_key.as_slice() < key)
                {
                    for object_ref in &newer_held.postings {
                        visitor(newer_key, *object_ref);
                    }
                }
                if newer
                    .peek()
                    .is_some_and(|(newer_key, _)| newer_key.as_slice() == key)
                {
                    return;
                }
                for object_ref in postings {
                    visitor(key, *object_ref);
                }
            })?;
        }
        for (key, held) in newer {
            for object_ref in &held.postings {
                visitor(key, *object_ref);
            }
        }
        Ok(())
    }

    /// Every target of `collection` and what refers to it through `field`.
    fn referrers_of_field(&self, collection: u16, field: &[u8]) -> Result<ReferrerMap, String> {
        let start = Bound::Included(collection.to_be_bytes().to_vec());
        let end = collection
            .checked_add(1)
            .map_or(Bound::Unbounded, |next| Bound::Excluded(next.to_be_bytes().to_vec()));
        let mut map = ReferrerMap::default();
        self.visit_range(start, end, &mut |key, row| {
            if let Some((_, target, held)) = referrer_key(key) {
                if held == field {
                    map.entry(target).or_default().insert(row);
                }
            }
        })?;
        Ok(map)
    }
}

/// About what a map takes: an entry and its spare room for each target, and
/// what its postings hold apart from it.
fn referrer_map_bytes(map: &ReferrerMap) -> usize {
    let entry = std::mem::size_of::<(ObjRef, Postings)>() + 1;
    map.capacity() * entry
        + map
            .values()
            .map(|postings| match postings {
                Postings::Empty | Postings::One(_) => 0,
                Postings::Few(list) => list.capacity() * 8,
                Postings::Many(tree) => tree.len() * 16,
            })
            .sum::<usize>()
}

impl std::fmt::Debug for BTreeIndex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("BTreeIndex").finish_non_exhaustive()
    }
}

impl BTreeIndex {
    pub fn create(_order: usize, _flags: u32) -> Result<Self, String> {
        Ok(Self::default())
    }

    /// What this index is laid over, if anything.
    pub(crate) fn base(&self) -> Option<Arc<dyn OrderedIndexBase>> {
        self.inner.read().ok().and_then(|inner| inner.base.clone())
    }

    pub(crate) fn with_base(base: Arc<dyn OrderedIndexBase>) -> Self {
        Self {
            inner: RwLock::new(BTreeIndexInner {
                base: Some(base),
                ..BTreeIndexInner::default()
            }),
        }
    }

    pub(crate) fn replace_base_preserving_dirty(
        &self,
        base: Arc<dyn OrderedIndexBase>,
    ) -> Result<(), String> {
        let mut inner = self
            .inner
            .write()
            .map_err(|_| "B-tree write lock poisoned".to_string())?;
        inner.entries.retain(|_, held| held.dirty);
        // The maps stay: a checkpoint moves the postings and does not
        // change them.
        inner.base = Some(base);
        Ok(())
    }

    /// Read the map from each row of `collection` to what refers to it
    /// through `field`. It is built once the lookups made of that field
    /// pass `worth`, `lookups` of them now among those. `None` while there
    /// is no map.
    pub(crate) fn with_referrers<Answer>(
        &self,
        collection: u16,
        field: &[u8],
        lookups: usize,
        worth: usize,
        bound: &Arc<IndexPageBound>,
        read: impl FnOnce(&ReferrerMap) -> Answer,
    ) -> Result<Option<Answer>, String> {
        if !REFERRER_MAPS.with(std::cell::Cell::get) {
            return Ok(None);
        }
        let held = |held: &FieldMap| held.collection == collection && *held.field == *field;
        {
            let inner = self
                .inner
                .read()
                .map_err(|_| "B-tree read lock poisoned".to_string())?;
            if let Some(known) = inner.maps.iter().find(|known| held(known)) {
                match &known.built {
                    Built::Map { map, .. } => return Ok(Some(read(map))),
                    Built::TooLarge => return Ok(None),
                    Built::NotYet => {
                        let asked = known.asked.fetch_add(lookups, Ordering::Relaxed);
                        if asked.saturating_add(lookups) <= worth {
                            return Ok(None);
                        }
                    }
                }
            }
        }
        let mut inner = self
            .inner
            .write()
            .map_err(|_| "B-tree write lock poisoned".to_string())?;
        let at = match inner.maps.iter().position(held) {
            Some(at) => at,
            None => {
                inner.maps.push(FieldMap {
                    collection,
                    field: field.into(),
                    asked: AtomicUsize::new(lookups),
                    built: Built::NotYet,
                });
                inner.maps.len() - 1
            }
        };
        if matches!(inner.maps[at].built, Built::NotYet)
            && inner.maps[at].asked.load(Ordering::Relaxed) > worth
        {
            let map = inner.referrers_of_field(collection, field)?;
            let bytes = referrer_map_bytes(&map);
            inner.maps[at].built = if bound.take(bytes) {
                REFERRER_MAPS_BUILT.with(|built| built.set(built.get() + 1));
                Built::Map { map, bytes, bound: bound.clone() }
            } else {
                Built::TooLarge
            };
        }
        Ok(match &inner.maps[at].built {
            Built::Map { map, .. } => Some(read(map)),
            _ => None,
        })
    }

    /// How many keys are held in memory over the base, and roughly what
    /// they take.
    pub(crate) fn held_in_memory(&self) -> (usize, usize) {
        let Ok(inner) = self.inner.read() else {
            return (0, 0);
        };
        let entry = |key: &Vec<u8>| key.len() + 3 * std::mem::size_of::<usize>() + 16;
        let postings = |postings: &Postings| match postings {
            Postings::Empty | Postings::One(_) => 0,
            Postings::Few(list) => list.len() * 8 + 16,
            Postings::Many(tree) => tree.len() * 16,
        };
        let bytes: usize = inner
            .entries
            .iter()
            .map(|(key, held)| entry(key) + std::mem::size_of::<Held>() + postings(&held.postings))
            .sum::<usize>();
        (inner.entries.len(), bytes)
    }

    pub(crate) fn clear_overlay(&self) -> Result<(), String> {
        let mut inner = self
            .inner
            .write()
            .map_err(|_| "B-tree write lock poisoned".to_string())?;
        inner.entries.clear();
        inner.dirty = 0;
        inner.maps.clear();
        Ok(())
    }

    pub(crate) fn install_overlay_key(
        &self,
        key: Vec<u8>,
        postings: Option<Vec<ObjRef>>,
    ) -> Result<(), String> {
        let mut inner = self
            .inner
            .write()
            .map_err(|_| "B-tree write lock poisoned".to_string())?;
        inner.maps.clear();
        // Whether the key had changed since the last checkpoint is not
        // changed by this.
        let held = inner.entries.entry(key).or_default();
        held.postings = postings.unwrap_or_default().into_iter().collect();
        Ok(())
    }

    pub(crate) fn visit_entries(
        &self,
        visitor: &mut dyn FnMut(&[u8], &[ObjRef]) -> Result<(), String>,
    ) -> Result<(), String> {
        let (base, overlays) = {
            let inner = self
                .inner
                .read()
                .map_err(|_| "B-tree read lock poisoned".to_string())?;
            let overlays = inner
                .entries
                .iter()
                .map(|(key, held)| {
                    let now = (!held.postings.is_empty())
                        .then(|| held.postings.iter().copied().collect::<Vec<_>>());
                    (key.clone(), now)
                })
                .collect::<BTreeMap<_, _>>();
            (inner.base.clone(), overlays)
        };
        let mut overlays = overlays.into_iter().peekable();
        if let Some(base) = base {
            base.visit_entries(&mut |base_key, base_postings| {
                while overlays
                    .peek()
                    .is_some_and(|(overlay_key, _)| overlay_key.as_slice() < base_key)
                {
                    let (key, postings) = overlays.next().unwrap();
                    visit_overlay(visitor, key, postings)?;
                }
                if overlays
                    .peek()
                    .is_some_and(|(overlay_key, _)| overlay_key.as_slice() == base_key)
                {
                    let (key, postings) = overlays.next().unwrap();
                    visit_overlay(visitor, key, postings)
                } else {
                    visitor(base_key, base_postings)
                }
            })?;
        }
        for (key, postings) in overlays {
            visit_overlay(visitor, key, postings)?;
        }
        Ok(())
    }

    /// Whether the index answers from pages with nothing laid over them.
    pub(crate) fn is_base_alone(&self) -> bool {
        self.inner.read().is_ok_and(|inner| {
            inner.base.is_some() && inner.entries.is_empty()
        })
    }

    /// For each key laid over the pages: what the pages hold under it and
    /// what the index now answers. Only the pages those keys fall on are
    /// read.
    pub(crate) fn visit_changes_to_base(
        &self,
        visitor: &mut dyn FnMut(&[ObjRef], &[ObjRef]) -> Result<(), String>,
    ) -> Result<(), String> {
        let (base, overlays) = {
            let inner = self
                .inner
                .read()
                .map_err(|_| "B-tree read lock poisoned".to_string())?;
            let overlays = inner
                .entries
                .iter()
                .map(|(key, held)| (key.clone(), held.postings.iter().copied().collect::<Vec<_>>()))
                .collect::<BTreeMap<_, _>>();
            (inner.base.clone(), overlays)
        };
        for (key, now) in overlays {
            let before = match &base {
                Some(base) => base.search_key(&key)?,
                None => Vec::new(),
            };
            visitor(&before, &now)?;
        }
        Ok(())
    }

    pub fn insert_key(&self, key: Vec<u8>, value: ObjRef, unique: bool) -> Result<(), String> {
        let mut inner = self
            .inner
            .write()
            .map_err(|_| "B-tree write lock poisoned".to_string())?;
        let BTreeIndexInner { entries, dirty, base, maps } = &mut *inner;
        let place = match entries.entry(key) {
            // Held already, if only as a key that is gone.
            Entry::Occupied(place) => place,
            // A key first touched since the checkpoint starts from what the
            // checkpoint holds for it.
            Entry::Vacant(place) => {
                let held = match base {
                    Some(base) => base.search_key(place.key())?,
                    None => Vec::new(),
                };
                place.insert_entry(Held::clean(held.into_iter().collect()))
            }
        };
        let key = place.key().as_slice();
        Self::unique_or_same(place.get(), value, unique)?;
        // The key is read for the maps before the entry is changed.
        BTreeIndexInner::map_changed_if_new(maps, key, place.get(), value);
        let held = place.into_mut();
        if held.postings.insert(value) && !std::mem::replace(&mut held.dirty, true) {
            *dirty += 1;
        }
        Ok(())
    }

    fn unique_or_same(held: &Held, value: ObjRef, unique: bool) -> Result<(), String> {
        if unique && !held.postings.is_empty() && !held.postings.contains(&value) {
            return Err("unique index key already belongs to another object".to_string());
        }
        Ok(())
    }

    pub fn search_key(&self, key: &[u8]) -> Result<Vec<ObjRef>, String> {
        let inner = self
            .inner
            .read()
            .map_err(|_| "B-tree read lock poisoned".to_string())?;
        if let Some(held) = inner.entries.get(key) {
            return Ok(held.postings.iter().copied().collect());
        }
        inner
            .base
            .as_ref()
            .map(|base| base.search_key(key))
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    pub fn delete_key(&self, key: &[u8], value: ObjRef) -> Result<bool, String> {
        let mut inner = self
            .inner
            .write()
            .map_err(|_| "B-tree write lock poisoned".to_string())?;
        let BTreeIndexInner { entries, dirty, base, maps } = &mut *inner;
        if !entries.contains_key(key) {
            // A key first touched since the checkpoint starts from what the
            // checkpoint holds for it, and is not held if that is nothing.
            let Some(base) = base else {
                return Ok(false);
            };
            let below = base.search_key(key)?;
            if below.is_empty() {
                return Ok(false);
            }
            entries.insert(key.to_vec(), Held::clean(below.into_iter().collect()));
        }
        let Some(held) = entries.get_mut(key) else {
            return Ok(false);
        };
        // Left with no objects, the entry stays to say the key is gone.
        let removed = held.postings.remove(&value);
        if removed {
            if !std::mem::replace(&mut held.dirty, true) {
                *dirty += 1;
            }
            BTreeIndexInner::map_changed(maps, key, value, false);
        }
        Ok(removed)
    }

    /// Take out everything under the keys that begin with `prefix`.
    pub(crate) fn delete_prefix(&self, prefix: [u8; 8]) -> Result<(), String> {
        let end = u64::from_be_bytes(prefix)
            .checked_add(1)
            .map_or(Bound::Unbounded, |next| Bound::Excluded(next.to_be_bytes().to_vec()));
        let (entries, _) =
            self.range_entry_page(Bound::Included(prefix.to_vec()), end, None, None, false)?;
        for (key, value) in entries {
            self.delete_key(&key, value)?;
        }
        Ok(())
    }

    pub fn range_keys(&self, start: &[u8], end: &[u8]) -> Result<Vec<ObjRef>, String> {
        if start > end {
            return Ok(Vec::new());
        }
        Ok(self
            .merged_entries(
                Bound::Included(start.to_vec()),
                Bound::Included(end.to_vec()),
                None,
                false,
            )?
            .into_iter()
            .flat_map(|(_, postings)| postings.into_iter())
            .collect())
    }

    pub fn range_key_bounds(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
    ) -> Result<Vec<ObjRef>, String> {
        self.range_key_bounds_limit(start, end, None)
    }

    pub fn range_key_bounds_limit(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        limit: Option<usize>,
    ) -> Result<Vec<ObjRef>, String> {
        Ok(self.range_key_page(start, end, None, limit, false)?.0)
    }

    pub(crate) fn range_key_page(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        after: Option<(&[u8], ObjRef)>,
        limit: Option<usize>,
        descending: bool,
    ) -> Result<(Vec<ObjRef>, Option<(Vec<u8>, ObjRef)>), String> {
        let (entries, next) = self.range_entry_page(start, end, after, limit, descending)?;
        Ok((
            entries
                .into_iter()
                .map(|(_, object_ref)| object_ref)
                .collect(),
            next,
        ))
    }

    /// Show `visitor` every posting whose key is in the range, in order of
    /// key and then of posting, without copying keys where the index can
    /// lend them.
    pub(crate) fn visit_range(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        visitor: &mut dyn FnMut(&[u8], ObjRef),
    ) -> Result<(), String> {
        let inner = self
            .inner
            .read()
            .map_err(|_| "B-tree read lock poisoned".to_string())?;
        inner.visit_range(start, end, visitor)
    }

    /// Add the postings of one key to a page, in the page's direction, those
    /// past the cursor, until the page holds `take`.
    fn give<'a>(
        page: &mut Vec<(Vec<u8>, ObjRef)>,
        key: &[u8],
        postings: impl DoubleEndedIterator<Item = &'a ObjRef>,
        after: Option<(&[u8], ObjRef)>,
        take: Option<usize>,
        descending: bool,
    ) {
        let wanted = take.unwrap_or(usize::MAX);
        let mut add = |object_ref: ObjRef| {
            if page.len() >= wanted {
                return false;
            }
            let past = after.is_none_or(|(cursor_key, cursor_ref)| {
                if descending {
                    key < cursor_key || (key == cursor_key && object_ref < cursor_ref)
                } else {
                    key > cursor_key || (key == cursor_key && object_ref > cursor_ref)
                }
            });
            if past {
                page.push((key.to_vec(), object_ref));
            }
            true
        };
        let mut postings = postings.copied();
        if descending {
            postings.rev().all(&mut add);
        } else {
            postings.all(&mut add);
        }
    }

    /// The first `take` postings of a range, read by going through the
    /// checkpoint and what is held in memory side by side: a key in memory
    /// stands for the checkpoint's, and a removed one is passed over.
    /// Nothing is gathered first, so what a read costs does not grow with
    /// the changes outside its page. `None` when the checkpoint gives keys
    /// out of order.
    #[allow(clippy::type_complexity)]
    fn walk_together(
        &self,
        start: &Bound<Vec<u8>>,
        end: &Bound<Vec<u8>>,
        after: Option<(&[u8], ObjRef)>,
        take: Option<usize>,
        descending: bool,
    ) -> Result<Option<Vec<(Vec<u8>, ObjRef)>>, String> {
        // Held until both sources have been read, so that they and the
        // removed keys are of one moment.
        let inner = self
            .inner
            .read()
            .map_err(|_| "B-tree read lock poisoned".to_string())?;
        let range = inner.entries.range((start.clone(), end.clone()));
        let range: Box<dyn Iterator<Item = (&Vec<u8>, &Held)>> = if descending {
            Box::new(range.rev())
        } else {
            Box::new(range)
        };
        let mut memory = range.peekable();
        let wanted = take.unwrap_or(usize::MAX);
        let mut page = Vec::new();
        let held = |page: &mut Vec<(Vec<u8>, ObjRef)>, key: &[u8], postings: &Postings| {
            Self::give(page, key, postings.iter(), after, take, descending);
        };
        // What is left of the checkpoint's range, and how much to ask of it.
        let (mut from, mut to) = (start.clone(), end.clone());
        let mut request = take;
        loop {
            let entries = match &inner.base {
                Some(base) => base.range_entries_from(from.clone(), to.clone(), request, descending)?,
                None => Vec::new(),
            };
            let in_order = |pair: &[(Vec<u8>, Vec<ObjRef>)]| {
                if descending {
                    pair[0].0 > pair[1].0
                } else {
                    pair[0].0 < pair[1].0
                }
            };
            if !entries.windows(2).all(in_order) {
                return Ok(None);
            }
            // Fewer than were asked for are all there are.
            let complete = request.is_none_or(|request| {
                entries.iter().map(|(_, postings)| postings.len()).sum::<usize>() < request
            });
            let before = page.len();
            for (key, postings) in &entries {
                while page.len() < wanted {
                    let Some((mine, mine_held)) = memory
                        .next_if(|(mine, _)| if descending { *mine > key } else { *mine < key })
                    else {
                        break;
                    };
                    held(&mut page, mine, &mine_held.postings);
                }
                if page.len() >= wanted {
                    break;
                }
                // Held in memory, the key is as it is there: with no
                // objects if it is gone.
                if let Some((mine, mine_held)) = memory.next_if(|(mine, _)| *mine == key) {
                    held(&mut page, mine, &mine_held.postings);
                } else {
                    Self::give(&mut page, key, postings.iter(), after, take, descending);
                }
            }
            if page.len() >= wanted {
                break;
            }
            match entries.last() {
                Some((last, _)) if !complete => {
                    if descending {
                        to = Bound::Excluded(last.clone());
                    } else {
                        from = Bound::Excluded(last.clone());
                    }
                    // Removed entries left the page short. Ask for what it
                    // still lacks, or for much more if the last batch was
                    // mostly removed ones.
                    let gained = page.len() - before;
                    request = request.map(|request| {
                        if gained >= request / 2 {
                            wanted - page.len()
                        } else {
                            request.saturating_mul(4)
                        }
                    });
                }
                _ => {
                    for (mine, held_postings) in memory {
                        if page.len() >= wanted {
                            break;
                        }
                        held(&mut page, mine, &held_postings.postings);
                    }
                    break;
                }
            }
        }
        Ok(Some(page))
    }

    pub(crate) fn range_entry_page(
        &self,
        mut start: Bound<Vec<u8>>,
        mut end: Bound<Vec<u8>>,
        after: Option<(&[u8], ObjRef)>,
        limit: Option<usize>,
        descending: bool,
    ) -> Result<(Vec<(Vec<u8>, ObjRef)>, Option<(Vec<u8>, ObjRef)>), String> {
        let lower = match &start {
            Bound::Included(value) | Bound::Excluded(value) => Some(value),
            Bound::Unbounded => None,
        };
        let upper = match &end {
            Bound::Included(value) | Bound::Excluded(value) => Some(value),
            Bound::Unbounded => None,
        };
        if let (Some(lower), Some(upper)) = (lower, upper) {
            if lower > upper
                || (lower == upper
                    && (matches!(&start, Bound::Excluded(_)) || matches!(&end, Bound::Excluded(_))))
            {
                return Ok((Vec::new(), None));
            }
        }
        if limit == Some(0) {
            return Ok((Vec::new(), None));
        }
        if let Some((cursor_key, _)) = after {
            if descending {
                let can_seek = match &end {
                    Bound::Unbounded => true,
                    Bound::Included(upper) => cursor_key <= upper.as_slice(),
                    Bound::Excluded(upper) => cursor_key < upper.as_slice(),
                };
                if can_seek {
                    end = Bound::Included(cursor_key.to_vec());
                }
            } else {
                let can_seek = match &start {
                    Bound::Unbounded => true,
                    Bound::Included(lower) => cursor_key >= lower.as_slice(),
                    Bound::Excluded(lower) => cursor_key > lower.as_slice(),
                };
                if can_seek {
                    start = Bound::Included(cursor_key.to_vec());
                }
            }
        }
        let lower = match &start {
            Bound::Included(value) | Bound::Excluded(value) => Some(value),
            Bound::Unbounded => None,
        };
        let upper = match &end {
            Bound::Included(value) | Bound::Excluded(value) => Some(value),
            Bound::Unbounded => None,
        };
        if let (Some(lower), Some(upper)) = (lower, upper) {
            if lower > upper
                || (lower == upper
                    && (matches!(&start, Bound::Excluded(_)) || matches!(&end, Bound::Excluded(_))))
            {
                return Ok((Vec::new(), None));
            }
        }
        // One entry is lookahead for `has_more`. After a keyset seek, the
        // source range deliberately includes the cursor key so duplicate
        // postings can resume within that key; reserve one additional source
        // key because the cursor entry itself is filtered below.
        let take = limit.map(|limit| {
            limit
                .saturating_add(1)
                .saturating_add(usize::from(after.is_some()))
        });
        let base_only = {
            let inner = self
                .inner
                .read()
                .map_err(|_| "B-tree read lock poisoned".to_string())?;
            inner.entries.is_empty()
                .then(|| inner.base.clone())
                .flatten()
        };
        if let Some(base) = base_only {
            let entries = base.range_entries_from(start, end, take, descending)?;
            let mut page = if descending {
                entries
                    .into_iter()
                    .flat_map(|(key, postings)| {
                        postings
                            .into_iter()
                            .rev()
                            .map(move |object_ref| (key.clone(), object_ref))
                    })
                    .filter(|(key, object_ref)| {
                        after.is_none_or(|(cursor_key, cursor_ref)| {
                            key.as_slice() < cursor_key
                                || (key.as_slice() == cursor_key && *object_ref < cursor_ref)
                        })
                    })
                    .take(take.unwrap_or(usize::MAX))
                    .collect::<Vec<_>>()
            } else {
                entries
                    .into_iter()
                    .flat_map(|(key, postings)| {
                        postings
                            .into_iter()
                            .map(move |object_ref| (key.clone(), object_ref))
                    })
                    .filter(|(key, object_ref)| {
                        after.is_none_or(|(cursor_key, cursor_ref)| {
                            key.as_slice() > cursor_key
                                || (key.as_slice() == cursor_key && *object_ref > cursor_ref)
                        })
                    })
                    .take(take.unwrap_or(usize::MAX))
                    .collect::<Vec<_>>()
            };
            // A resumed read asks its source for one entry more, for the
            // cursor's own, which is dropped above and never counted. Left
            // in, the page would be one row longer than asked for.
            if let Some(limit) = limit {
                page.truncate(limit.saturating_add(1));
            }
            let has_more = limit.is_some_and(|limit| page.len() > limit);
            if has_more {
                page.pop();
            }
            let next = has_more.then(|| page.last().cloned()).flatten();
            return Ok((page, next));
        }
        // With nothing checkpointed beneath them, the entries held in memory
        // are the whole index and are read where they lie.
        {
            let inner = self
                .inner
                .read()
                .map_err(|_| "B-tree read lock poisoned".to_string())?;
            if inner.base.is_none() {
                let wanted = take.unwrap_or(usize::MAX);
                let mut page = Vec::new();
                let passes = |key: &[u8], object_ref: ObjRef| {
                    after.is_none_or(|(cursor_key, cursor_ref)| {
                        if descending {
                            key < cursor_key || (key == cursor_key && object_ref < cursor_ref)
                        } else {
                            key > cursor_key || (key == cursor_key && object_ref > cursor_ref)
                        }
                    })
                };
                let range = inner.entries.range((start, end));
                if descending {
                    'keys: for (key, held) in range.rev() {
                        for object_ref in held.postings.iter().rev().copied() {
                            if page.len() >= wanted {
                                break 'keys;
                            }
                            if passes(key, object_ref) {
                                page.push((key.clone(), object_ref));
                            }
                        }
                    }
                } else {
                    'keys: for (key, held) in range {
                        for object_ref in held.postings.iter().copied() {
                            if page.len() >= wanted {
                                break 'keys;
                            }
                            if passes(key, object_ref) {
                                page.push((key.clone(), object_ref));
                            }
                        }
                    }
                }
                // A resumed read asks its source for one entry more, for the
            // cursor's own, which is dropped above and never counted. Left
            // in, the page would be one row longer than asked for.
            if let Some(limit) = limit {
                page.truncate(limit.saturating_add(1));
            }
            let has_more = limit.is_some_and(|limit| page.len() > limit);
                if has_more {
                    page.pop();
                }
                let next = has_more.then(|| page.last().cloned()).flatten();
                return Ok((page, next));
            }
        }
        let page = self.walk_together(&start, &end, after, take, descending)?;
        let mut page = match page {
            Some(page) => page,
            // A checkpoint whose keys are not in order cannot be walked, so
            // the whole range is gathered and sorted.
            None => {
                let entries = self.merged_entries(start.clone(), end.clone(), None, descending)?;
                let mut page = Vec::new();
                let mut give = |key: &Vec<u8>, postings: &Postings| {
                    Self::give(&mut page, key, postings.iter(), after, take, descending)
                };
                if descending {
                    entries.iter().rev().for_each(|(key, postings)| give(key, postings));
                } else {
                    entries.iter().for_each(|(key, postings)| give(key, postings));
                }
                page
            }
        };
        // A resumed read asks its source for one entry more, for the
        // cursor's own, which is dropped above and never counted. Left
        // in, the page would be one row longer than asked for.
        if let Some(limit) = limit {
            page.truncate(limit.saturating_add(1));
        }
        let has_more = limit.is_some_and(|limit| page.len() > limit);
        if has_more {
            page.pop();
        }
        let next = has_more.then(|| page.last().cloned()).flatten();
        Ok((page, next))
    }

    pub(crate) fn snapshot(&self) -> Result<Vec<(Vec<u8>, Vec<ObjRef>)>, String> {
        Ok(self
            .merged_entries(Bound::Unbounded, Bound::Unbounded, None, false)?
            .iter()
            .map(|(key, postings)| (key.clone(), postings.iter().copied().collect()))
            .collect())
    }

    fn merged_entries(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        limit: Option<usize>,
        descending: bool,
    ) -> Result<BTreeMap<Vec<u8>, Postings>, String> {
        Ok(self.merged_reach(start, end, limit, descending)?.0)
    }

    /// The entries of a range with what is held in memory laid over what is
    /// checkpointed, and whether that is all of the range.
    ///
    /// With a limit each source is read only so far: the checkpoint until
    /// it has given `limit` postings, memory for `limit` keys. Past where
    /// either stopped, the other can no longer be trusted: a checkpointed
    /// key there may have been replaced or removed in memory, and a key in
    /// memory there may have checkpointed keys before it that were never
    /// read. So the answer ends at the nearer of the two stops, and says
    /// whether it was cut. A caller that needs more asks again for more.
    fn merged_reach(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        limit: Option<usize>,
        descending: bool,
    ) -> Result<(BTreeMap<Vec<u8>, Postings>, bool), String> {
        // Held until both sources have been read, so that they and the
        // removed keys are of one moment.
        let inner = self
            .inner
            .read()
            .map_err(|_| "B-tree read lock poisoned".to_string())?;
        // Removed keys are looked up as the read reaches them, not gathered
        // first: a range can have lost many more keys since the last
        // checkpoint than this read will pass. The checkpoint may still
        // give keys that have since been removed, so it is asked for that
        // many postings more, once it is known how many there were.
        let mut extra = 0usize;
        let (base_limit, base_entries, removed) = loop {
            let base_limit = limit.map(|limit| limit.saturating_add(extra));
            let entries = inner
                .base
                .as_ref()
                .map(|base| base.range_entries_from(start.clone(), end.clone(), base_limit, descending))
                .transpose()?
                .unwrap_or_default();
            let mut removed = Vec::new();
            let (mut given, mut lost) = (0usize, 0usize);
            for (at, (key, postings)) in entries.iter().enumerate() {
                given += postings.len();
                if inner.entries.get(key).is_some_and(|held| held.postings.is_empty()) {
                    lost += postings.len();
                    removed.push(at);
                }
            }
            if lost <= extra || base_limit.is_none_or(|limit| given < limit) {
                break (base_limit, entries, removed);
            }
            extra = lost.max(extra.saturating_mul(2));
        };
        let local: Vec<_> = {
            // Keys that are gone are not among what is held: they only
            // take keys out of what the checkpoint gave, above.
            let range = inner
                .entries
                .range((start, end))
                .filter(|(_, held)| !held.postings.is_empty());
            let take = base_limit.unwrap_or(usize::MAX);
            let copy = |(key, held): (&Vec<u8>, &Held)| (key.clone(), held.postings.clone());
            match descending {
                true => range.rev().take(take).map(copy).collect(),
                false => range.take(take).map(copy).collect(),
            }
        };
        drop(inner);
        // Where each source may have stopped short of the range's end. The
        // checkpoint stops only once it has given its limit in postings.
        let base_stop = base_limit
            .filter(|limit| {
                base_entries
                    .iter()
                    .map(|(_, postings)| postings.len())
                    .sum::<usize>()
                    >= *limit
            })
            .and_then(|_| base_entries.last().map(|(key, _)| key.clone()));
        let local_stop = base_limit
            .filter(|limit| local.len() >= *limit)
            .and_then(|_| local.last().map(|(key, _)| key.clone()));
        let stop = match (base_stop, local_stop) {
            (Some(base), Some(local)) => Some(if descending { base.max(local) } else { base.min(local) }),
            (stop, None) | (None, stop) => stop,
        };
        let mut removed = removed.into_iter().peekable();
        let mut merged = base_entries
            .into_iter()
            .enumerate()
            .filter(|(at, _)| removed.next_if_eq(at).is_none())
            .map(|(_, (key, postings))| (key, postings.into_iter().collect()))
            .collect::<BTreeMap<_, _>>();
        for (key, postings) in local {
            merged.insert(key, postings);
        }
        if let Some(stop) = &stop {
            merged.retain(|key, _| if descending { key >= stop } else { key <= stop });
        }
        Ok((merged, stop.is_none()))
    }

    pub(crate) fn take_delta(&self) -> Result<Vec<(Vec<u8>, Option<Vec<ObjRef>>)>, String> {
        let mut inner = self
            .inner
            .write()
            .map_err(|_| "B-tree write lock poisoned".to_string())?;
        let mut delta = Vec::with_capacity(std::mem::take(&mut inner.dirty));
        if delta.capacity() == 0 {
            return Ok(delta);
        }
        for (key, held) in &mut inner.entries {
            if std::mem::take(&mut held.dirty) {
                let now = (!held.postings.is_empty())
                    .then(|| held.postings.iter().copied().collect());
                delta.push((key.clone(), now));
            }
        }
        Ok(delta)
    }

    pub(crate) fn mark_clean(&self) -> Result<(), String> {
        let mut inner = self
            .inner
            .write()
            .map_err(|_| "B-tree write lock poisoned".to_string())?;
        if std::mem::take(&mut inner.dirty) > 0 {
            for held in inner.entries.values_mut() {
                held.dirty = false;
            }
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn delta_size_estimate(&self) -> Result<u64, String> {
        let inner = self
            .inner
            .read()
            .map_err(|_| "B-tree read lock poisoned".to_string())?;
        Ok(inner.entries.iter().filter(|(_, held)| held.dirty).fold(0u64, |total, (key, held)| {
            total.saturating_add(8 + key.len() as u64 + held.postings.len() as u64 * 8)
        }))
    }

    pub fn insert(&self, key: u64, value: ObjRef) -> Result<(), String> {
        self.insert_key(key.to_be_bytes().to_vec(), value, false)
    }

    pub fn search(&self, key: u64) -> Result<Option<ObjRef>, String> {
        Ok(self.search_key(&key.to_be_bytes())?.into_iter().next())
    }

    pub fn delete(&self, key: u64) -> Result<bool, String> {
        let key = key.to_be_bytes();
        let values = self.search_key(&key)?;
        let mut removed = false;
        for value in values {
            removed |= self.delete_key(&key, value)?;
        }
        Ok(removed)
    }

    pub fn range_query(&self, start: u64, end: u64) -> Result<Vec<ObjRef>, String> {
        self.range_keys(&start.to_be_bytes(), &end.to_be_bytes())
    }
}

fn visit_overlay(
    visitor: &mut dyn FnMut(&[u8], &[ObjRef]) -> Result<(), String>,
    key: Vec<u8>,
    postings: Option<Vec<ObjRef>>,
) -> Result<(), String> {
    if let Some(postings) = postings {
        visitor(&key, &postings)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Value;
    use crate::storage_engine::TypedKey;

    struct TestBase(BTreeMap<Vec<u8>, Vec<ObjRef>>);

    impl OrderedIndexBase for TestBase {
        fn search_key(&self, key: &[u8]) -> Result<Vec<ObjRef>, String> {
            Ok(self.0.get(key).cloned().unwrap_or_default())
        }

        fn range_entries(
            &self,
            start: Bound<Vec<u8>>,
            end: Bound<Vec<u8>>,
            limit: Option<usize>,
            descending: bool,
        ) -> Result<Vec<(Vec<u8>, Vec<ObjRef>)>, String> {
            let entries = self.0.range((start, end));
            Ok(if descending {
                match limit {
                    Some(limit) => entries
                        .rev()
                        .take(limit)
                        .map(|(key, postings)| (key.clone(), postings.clone()))
                        .collect(),
                    None => entries
                        .rev()
                        .map(|(key, postings)| (key.clone(), postings.clone()))
                        .collect(),
                }
            } else {
                match limit {
                    Some(limit) => entries
                        .take(limit)
                        .map(|(key, postings)| (key.clone(), postings.clone()))
                        .collect(),
                    None => entries
                        .map(|(key, postings)| (key.clone(), postings.clone()))
                        .collect(),
                }
            })
        }

        fn visit_entries(
            &self,
            visitor: &mut dyn FnMut(&[u8], &[ObjRef]) -> Result<(), String>,
        ) -> Result<(), String> {
            for (key, postings) in &self.0 {
                visitor(key, postings)?;
            }
            Ok(())
        }
    }

    /// A page read by walking the checkpoint and the changes together is the
    /// page of the two gathered and sorted: whatever was added, replaced or
    /// removed since, in either direction, resumed from any entry.
    #[test]
    fn a_page_walked_is_the_page_gathered() {
        let object = |id: u32| ObjRef::from_parts(1, id, 1);
        let key = |n: u64| vec![(n >> 8) as u8, n as u8];
        let mut random = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |limit: u64| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random % limit
        };
        for round in 0..400 {
            let base: BTreeMap<_, _> = (0..next(60))
                .map(|_| {
                    let postings = (0..1 + next(3)).map(|at| object(1 + at as u32 * 7)).collect();
                    (key(next(80)), postings)
                })
                .collect();
            let base: BTreeMap<Vec<u8>, Vec<ObjRef>> = base;
            let index = BTreeIndex::with_base(Arc::new(TestBase(base)));
            // Few changes some rounds, most of the range changed in others.
            for _ in 0..next(1 + round % 90) {
                let changed = key(next(80));
                let id = object(1 + next(20) as u32);
                if next(2) == 0 {
                    index.insert_key(changed, id, false).unwrap();
                } else {
                    for held in index.search_key(&changed).unwrap() {
                        if next(3) > 0 {
                            index.delete_key(&changed, held).unwrap();
                        }
                    }
                }
            }
            for _ in 0..40 {
                let (low, high) = (next(80), next(80));
                let (low, high) = (key(low.min(high)), key(low.max(high)));
                let start = [Bound::Included(low.clone()), Bound::Unbounded][next(2) as usize].clone();
                let end = [Bound::Included(high.clone()), Bound::Excluded(high), Bound::Unbounded]
                    [next(3) as usize]
                    .clone();
                let descending = next(2) == 0;
                let gathered = index
                    .merged_entries(start.clone(), end.clone(), None, descending)
                    .unwrap();
                let mut all: Vec<(Vec<u8>, ObjRef)> = gathered
                    .iter()
                    .flat_map(|(key, postings)| postings.iter().map(move |id| (key.clone(), *id)))
                    .collect();
                if descending {
                    all.reverse();
                }
                let after = (next(3) == 0 && !all.is_empty()).then(|| next(all.len() as u64) as usize);
                let cursor = after.map(|at| all[at].clone());
                let rest = &all[after.map_or(0, |at| at + 1)..];
                let limit = (next(5) > 0).then(|| 1 + next(12) as usize);
                let (page, more) = index
                    .range_entry_page(
                        start,
                        end,
                        cursor.as_ref().map(|(key, id)| (key.as_slice(), *id)),
                        limit,
                        descending,
                    )
                    .unwrap();
                let expected = &rest[..limit.map_or(rest.len(), |limit| limit.min(rest.len()))];
                assert_eq!(page, expected, "round {round}, limit {limit:?}, descending {descending}");
                assert_eq!(more.is_some(), expected.len() < rest.len(), "round {round}");
            }
        }
    }

    #[test]
    fn postings_stay_ordered_and_distinct_at_every_size() {
        let object = |id: u32| ObjRef::from_parts(1, id, 1);
        let mut postings = Postings::default();
        let mut expected = BTreeSet::new();
        // Past the size at which a list gives way to a tree, and back.
        let ids: Vec<u32> = (1..=200).map(|step| (step * 37) % 211 + 1).collect();
        for id in &ids {
            assert_eq!(postings.insert(object(*id)), expected.insert(object(*id)));
            assert!(!postings.insert(object(*id)), "a second insert adds nothing");
            assert_eq!(postings.len(), expected.len());
            assert!(postings.iter().copied().eq(expected.iter().copied()));
            assert!(postings.iter().rev().copied().eq(expected.iter().rev().copied()));
        }
        assert!(postings.contains(&object(ids[0])) && !postings.contains(&object(999)));
        assert!(!postings.remove(&object(999)));
        for id in &ids {
            assert_eq!(postings.remove(&object(*id)), expected.remove(&object(*id)));
            assert!(postings.iter().copied().eq(expected.iter().copied()));
        }
        assert!(postings.is_empty());

        // Collected from any order, with repeats.
        let collected: Postings = [object(3), object(1), object(3), object(2)].into_iter().collect();
        assert_eq!(collected.into_iter().collect::<Vec<_>>(), vec![object(1), object(2), object(3)]);
        assert_eq!([object(7)].into_iter().collect::<Postings>(), Postings::One(object(7)));
    }

    #[test]
    fn visiting_a_range_sees_what_a_page_of_it_holds() {
        let object = |id: u32| ObjRef::from_parts(1, id, 1);
        let visited = |index: &BTreeIndex, start: Bound<Vec<u8>>, end: Bound<Vec<u8>>| {
            let mut seen = Vec::new();
            index
                .visit_range(start, end, &mut |key, object_ref| seen.push((key.to_vec(), object_ref)))
                .unwrap();
            seen
        };
        let paged = |index: &BTreeIndex, start: Bound<Vec<u8>>, end: Bound<Vec<u8>>| {
            index.range_entry_page(start, end, None, None, false).unwrap().0
        };
        let ranges = || {
            vec![
                (Bound::Unbounded, Bound::Unbounded),
                (Bound::Included(b"b".to_vec()), Bound::Excluded(b"e".to_vec())),
                (Bound::Excluded(b"b".to_vec()), Bound::Included(b"e".to_vec())),
                (Bound::Included(b"bb".to_vec()), Bound::Unbounded),
                (Bound::Included(b"x".to_vec()), Bound::Included(b"z".to_vec())),
            ]
        };

        // Entries in memory only.
        let memory = BTreeIndex::default();
        for (key, id) in [("a", 1), ("b", 2), ("b", 3), ("d", 4), ("e", 5)] {
            memory.insert_key(key.as_bytes().to_vec(), object(id), false).unwrap();
        }
        // A checkpoint alone, then the same with newer entries over it: one
        // key replaced, one removed, one added between and one after.
        let base = || {
            Arc::new(TestBase(BTreeMap::from([
                (b"a".to_vec(), vec![object(1)]),
                (b"b".to_vec(), vec![object(2), object(3)]),
                (b"c".to_vec(), vec![object(6)]),
                (b"e".to_vec(), vec![object(5)]),
            ])))
        };
        let checkpointed = BTreeIndex::with_base(base());
        let layered = BTreeIndex::with_base(base());
        layered.insert_key(b"b".to_vec(), object(9), false).unwrap();
        assert!(layered.delete_key(b"c", object(6)).unwrap());
        layered.insert_key(b"bb".to_vec(), object(7), false).unwrap();
        layered.insert_key(b"f".to_vec(), object(8), false).unwrap();

        for index in [&memory, &checkpointed, &layered] {
            for (start, end) in ranges() {
                assert_eq!(
                    visited(index, start.clone(), end.clone()),
                    paged(index, start.clone(), end.clone()),
                    "{start:?}..{end:?}"
                );
            }
        }
        assert_eq!(
            visited(&layered, Bound::Unbounded, Bound::Unbounded)
                .iter()
                .map(|(key, object_ref)| (String::from_utf8(key.clone()).unwrap(), *object_ref))
                .collect::<Vec<_>>(),
            vec![
                ("a".to_string(), object(1)),
                ("b".to_string(), object(2)),
                ("b".to_string(), object(3)),
                ("b".to_string(), object(9)),
                ("bb".to_string(), object(7)),
                ("e".to_string(), object(5)),
                ("f".to_string(), object(8)),
            ]
        );
    }

    #[test]
    fn file_base_and_complete_key_overlay_merge_exactly() {
        let first = ObjRef::from_parts(1, 1, 1);
        let second = ObjRef::from_parts(1, 2, 1);
        let third = ObjRef::from_parts(1, 3, 1);
        let index = BTreeIndex::with_base(Arc::new(TestBase(BTreeMap::from([
            (b"a".to_vec(), vec![first]),
            (b"b".to_vec(), vec![second]),
        ]))));

        assert_eq!(index.search_key(b"a").unwrap(), vec![first]);
        assert!(index.delete_key(b"a", first).unwrap());
        assert!(index.search_key(b"a").unwrap().is_empty());
        index.insert_key(b"b".to_vec(), third, false).unwrap();
        index.insert_key(b"c".to_vec(), first, false).unwrap();
        assert_eq!(index.search_key(b"b").unwrap(), vec![second, third]);
        assert_eq!(
            index
                .range_key_bounds(Bound::Unbounded, Bound::Unbounded)
                .unwrap(),
            vec![second, third, first]
        );
        assert_eq!(
            index.take_delta().unwrap(),
            vec![
                (b"a".to_vec(), None),
                (b"b".to_vec(), Some(vec![second, third])),
                (b"c".to_vec(), Some(vec![first])),
            ]
        );
    }

    #[test]
    fn paged_merge_bounds_base_and_overlay_without_losing_order() {
        let object = |id| ObjRef::from_parts(1, id, 1);
        let index = BTreeIndex::with_base(Arc::new(TestBase(BTreeMap::from([
            (b"a".to_vec(), vec![object(1)]),
            (b"b".to_vec(), vec![object(2)]),
            (b"c".to_vec(), vec![object(3)]),
            (b"d".to_vec(), vec![object(4)]),
            (b"e".to_vec(), vec![object(5)]),
        ]))));
        assert!(index.delete_key(b"a", object(1)).unwrap());
        assert!(index.delete_key(b"b", object(2)).unwrap());
        index.insert_key(b"bb".to_vec(), object(6), false).unwrap();

        let (ascending, next) = index
            .range_entry_page(Bound::Unbounded, Bound::Unbounded, None, Some(3), false)
            .unwrap();
        assert_eq!(
            ascending
                .iter()
                .map(|(key, _)| key.as_slice())
                .collect::<Vec<_>>(),
            vec![b"bb".as_slice(), b"c".as_slice(), b"d".as_slice()]
        );
        assert_eq!(
            next.as_ref().map(|(key, _)| key.as_slice()),
            Some(b"d".as_slice())
        );

        let (descending, next) = index
            .range_entry_page(Bound::Unbounded, Bound::Unbounded, None, Some(3), true)
            .unwrap();
        assert_eq!(
            descending
                .iter()
                .map(|(key, _)| key.as_slice())
                .collect::<Vec<_>>(),
            vec![b"e".as_slice(), b"d".as_slice(), b"c".as_slice()]
        );
        assert_eq!(
            next.as_ref().map(|(key, _)| key.as_slice()),
            Some(b"c".as_slice())
        );
    }

    #[test]
    fn keyset_pagination_continues_beyond_the_second_page() {
        let object = |id| ObjRef::from_parts(1, id, 1);
        let index = BTreeIndex::with_base(Arc::new(TestBase(BTreeMap::from([
            (b"a".to_vec(), vec![object(1)]),
            (b"b".to_vec(), vec![object(2)]),
            (b"c".to_vec(), vec![object(3)]),
            (b"d".to_vec(), vec![object(4)]),
            (b"e".to_vec(), vec![object(5)]),
        ]))));

        let mut cursor: Option<(Vec<u8>, ObjRef)> = None;
        let mut keys = Vec::new();
        let mut page_count = 0;
        loop {
            let (page, next) = index
                .range_entry_page(
                    Bound::Unbounded,
                    Bound::Unbounded,
                    cursor
                        .as_ref()
                        .map(|(key, object_ref)| (key.as_slice(), *object_ref)),
                    Some(2),
                    false,
                )
                .unwrap();
            page_count += 1;
            keys.extend(page.into_iter().map(|(key, _)| key));
            let Some(next) = next else { break };
            cursor = Some(next);
        }

        assert_eq!(page_count, 3);
        assert_eq!(
            keys,
            [b"a", b"b", b"c", b"d", b"e"]
                .into_iter()
                .map(|key| key.to_vec())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn inclusive_range_keys_merge_untouched_base_entries_with_overlay() {
        let base_object = ObjRef::from_parts(1, 1, 1);
        let overlay_object = ObjRef::from_parts(1, 2, 1);
        let index = BTreeIndex::with_base(Arc::new(TestBase(BTreeMap::from([(
            b"b".to_vec(),
            vec![base_object],
        )]))));
        index
            .insert_key(b"c".to_vec(), overlay_object, false)
            .unwrap();
        assert_eq!(
            index.range_keys(b"a", b"z").unwrap(),
            vec![base_object, overlay_object]
        );
    }

    #[test]
    fn a_key_that_is_gone_is_held_as_gone_and_told_to_the_checkpoint_once() {
        let index = BTreeIndex::create(0, 0).unwrap();
        let (one, two) = (ObjRef::from_parts(1, 1, 1), ObjRef::from_parts(1, 2, 1));
        index.insert_key(b"a".to_vec(), one, false).unwrap();
        index.insert_key(b"b".to_vec(), two, false).unwrap();
        assert_eq!(
            index.take_delta().unwrap(),
            vec![(b"a".to_vec(), Some(vec![one])), (b"b".to_vec(), Some(vec![two]))]
        );
        assert!(index.take_delta().unwrap().is_empty(), "nothing changed since");

        assert!(index.delete_key(b"a", one).unwrap());
        assert!(!index.delete_key(b"a", one).unwrap(), "it is already gone");
        assert!(!index.delete_key(b"c", one).unwrap(), "it was never there");
        assert!(index.search_key(b"a").unwrap().is_empty());
        assert_eq!(index.range_keys(b"a", b"z").unwrap(), vec![two]);
        // Putting an object where it already is changes nothing.
        index.insert_key(b"b".to_vec(), two, false).unwrap();
        assert_eq!(index.take_delta().unwrap(), vec![(b"a".to_vec(), None)]);

        // A key that is gone can be taken by another object, unique or not.
        index.insert_key(b"a".to_vec(), two, true).unwrap();
        assert!(index.insert_key(b"a".to_vec(), one, true).is_err());
        assert_eq!(index.search_key(b"a").unwrap(), vec![two]);
        assert_eq!(index.take_delta().unwrap(), vec![(b"a".to_vec(), Some(vec![two]))]);
        index.delete_key(b"b", two).unwrap();
        index.mark_clean().unwrap();
        assert!(index.take_delta().unwrap().is_empty());
    }

    #[test]
    fn non_unique_keys_keep_all_postings_in_identity_order() {
        let index = BTreeIndex::create(16, 0).unwrap();
        let key = TypedKey::encode_one(&Value::String("error".into())).unwrap();
        let first = ObjRef::from_parts(1, 1, 1);
        let second = ObjRef::from_parts(1, 2, 1);
        index.insert_key(key.clone(), second, false).unwrap();
        index.insert_key(key.clone(), first, false).unwrap();
        assert_eq!(index.search_key(&key).unwrap(), vec![first, second]);
        assert!(index.delete_key(&key, first).unwrap());
        assert_eq!(index.search_key(&key).unwrap(), vec![second]);
    }

    #[test]
    fn unique_keys_reject_a_different_object_but_allow_idempotence() {
        let index = BTreeIndex::create(16, 0).unwrap();
        let key = TypedKey::encode_one(&Value::Integer(42)).unwrap();
        let owner = ObjRef::from_parts(1, 1, 1);
        index.insert_key(key.clone(), owner, true).unwrap();
        index.insert_key(key.clone(), owner, true).unwrap();
        assert!(index
            .insert_key(key, ObjRef::from_parts(1, 2, 1), true)
            .is_err());
    }

    #[test]
    fn typed_range_flattens_postings_without_losing_duplicates() {
        let index = BTreeIndex::create(16, 0).unwrap();
        for (object, value) in [(1, -5), (2, 0), (3, 0), (4, 10)] {
            index
                .insert_key(
                    TypedKey::encode_one(&Value::Integer(value)).unwrap(),
                    ObjRef::from_parts(1, object, 1),
                    false,
                )
                .unwrap();
        }
        let found = index
            .range_keys(
                &TypedKey::encode_one(&Value::Integer(-1)).unwrap(),
                &TypedKey::encode_one(&Value::Integer(5)).unwrap(),
            )
            .unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].object_id(), 2);
        assert_eq!(found[1].object_id(), 3);
    }

    #[test]
    fn excluded_and_contradictory_bounds_are_exact() {
        let index = BTreeIndex::create(16, 0).unwrap();
        for value in [1, 2, 3] {
            index
                .insert_key(
                    TypedKey::encode_one(&Value::Integer(value)).unwrap(),
                    ObjRef::from_parts(1, value as u32, 1),
                    false,
                )
                .unwrap();
        }
        let two = TypedKey::encode_one(&Value::Integer(2)).unwrap();
        let three = TypedKey::encode_one(&Value::Integer(3)).unwrap();
        assert_eq!(
            index
                .range_key_bounds(Bound::Excluded(two.clone()), Bound::Included(three.clone()))
                .unwrap()
                .len(),
            1
        );
        assert!(index
            .range_key_bounds(Bound::Excluded(two.clone()), Bound::Included(two))
            .unwrap()
            .is_empty());
        assert!(index
            .range_key_bounds(Bound::Included(three), Bound::Unbounded)
            .unwrap()
            .iter()
            .all(|reference| reference.object_id() == 3));
    }
}
