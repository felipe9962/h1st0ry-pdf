//! PDF objects. Cheap to clone (containers are reference counted) and `Send + Sync`.

use std::fmt;
use std::sync::Arc;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(pub Arc<[u8]>);

impl Name {
    pub fn new(b: &[u8]) -> Name {
        Name(Arc::from(b))
    }
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "/{}", String::from_utf8_lossy(&self.0))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct ObjRef {
    pub num: u32,
    pub generation: u16,
}

#[derive(Clone, Debug, Default)]
pub struct Dict {
    /// Sorted by key; duplicate keys keep the last value.
    entries: Vec<(Name, Object)>,
}

impl Dict {
    pub fn new() -> Dict {
        Dict { entries: Vec::new() }
    }

    /// Builds a dictionary from entries in file order.
    pub fn from_entries(mut entries: Vec<(Name, Object)>) -> Dict {
        if entries.len() > 1 {
            // Stable sort, then keep the last of each run of equal keys.
            entries.sort_by(|a, b| a.0.0.cmp(&b.0.0));
            let mut w = 0;
            for r in 0..entries.len() {
                if r + 1 < entries.len() && entries[r].0 == entries[r + 1].0 {
                    continue;
                }
                entries.swap(w, r);
                w += 1;
            }
            entries.truncate(w);
        }
        Dict { entries }
    }

    #[inline]
    pub fn get(&self, key: &[u8]) -> Option<&Object> {
        if self.entries.len() <= 8 {
            return self.entries.iter().find(|e| &*e.0.0 == key).map(|e| &e.1);
        }
        self.entries.binary_search_by(|e| (*e.0.0).cmp(key)).ok().map(|i| &self.entries[i].1)
    }

    pub fn contains(&self, key: &[u8]) -> bool {
        self.get(key).is_some()
    }

    pub fn insert(&mut self, key: &[u8], value: Object) {
        match self.entries.binary_search_by(|e| (*e.0.0).cmp(key)) {
            Ok(i) => self.entries[i].1 = value,
            Err(i) => self.entries.insert(i, (Name::new(key), value)),
        }
    }

    pub fn remove(&mut self, key: &[u8]) {
        if let Ok(i) = self.entries.binary_search_by(|e| (*e.0.0).cmp(key)) {
            self.entries.remove(i);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Name, &Object)> {
        self.entries.iter().map(|e| (&e.0, &e.1))
    }

    // Direct (unresolved) typed accessors.
    pub fn get_name(&self, key: &[u8]) -> Option<&[u8]> {
        self.get(key).and_then(|o| o.as_name())
    }
    pub fn get_int(&self, key: &[u8]) -> Option<i64> {
        self.get(key).and_then(|o| o.as_int())
    }
    pub fn get_num(&self, key: &[u8]) -> Option<f64> {
        self.get(key).and_then(|o| o.as_num())
    }
    pub fn get_bool(&self, key: &[u8]) -> Option<bool> {
        self.get(key).and_then(|o| o.as_bool())
    }
}

#[derive(Clone, Debug)]
pub enum StreamData {
    /// Raw (still filtered, possibly encrypted) bytes inside the file.
    File { offset: usize, len: usize },
    /// Already materialised bytes.
    Owned(Arc<[u8]>),
}

#[derive(Clone, Debug)]
pub struct Stream {
    pub dict: Dict,
    pub data: StreamData,
    /// Object identity, needed for decryption and caches. `num == 0` for synthetic streams.
    pub id: ObjRef,
}

#[derive(Clone, Debug, Default)]
pub enum Object {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(Name),
    Str(Arc<[u8]>),
    Array(Arc<Vec<Object>>),
    Dict(Arc<Dict>),
    Stream(Arc<Stream>),
    Ref(ObjRef),
}

impl Object {
    #[inline]
    pub fn is_null(&self) -> bool {
        matches!(self, Object::Null)
    }
    #[inline]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Object::Bool(b) => Some(*b),
            _ => None,
        }
    }
    /// Integer value; reals that are whole numbers are accepted (sloppy writers).
    #[inline]
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Object::Int(i) => Some(*i),
            Object::Real(r) if r.is_finite() && r.abs() < 9.0e15 => Some(*r as i64),
            _ => None,
        }
    }
    #[inline]
    pub fn as_num(&self) -> Option<f64> {
        match self {
            Object::Int(i) => Some(*i as f64),
            Object::Real(r) => Some(*r),
            _ => None,
        }
    }
    #[inline]
    pub fn as_name(&self) -> Option<&[u8]> {
        match self {
            Object::Name(n) => Some(&n.0),
            _ => None,
        }
    }
    #[inline]
    pub fn as_str(&self) -> Option<&[u8]> {
        match self {
            Object::Str(s) => Some(s),
            _ => None,
        }
    }
    #[inline]
    pub fn as_array(&self) -> Option<&[Object]> {
        match self {
            Object::Array(a) => Some(a),
            _ => None,
        }
    }
    /// The dictionary of a dict or of a stream.
    #[inline]
    pub fn as_dict(&self) -> Option<&Dict> {
        match self {
            Object::Dict(d) => Some(d),
            Object::Stream(s) => Some(&s.dict),
            _ => None,
        }
    }
    #[inline]
    pub fn as_stream(&self) -> Option<&Arc<Stream>> {
        match self {
            Object::Stream(s) => Some(s),
            _ => None,
        }
    }
    #[inline]
    pub fn as_ref(&self) -> Option<ObjRef> {
        match self {
            Object::Ref(r) => Some(*r),
            _ => None,
        }
    }
    pub fn is_name(&self, n: &[u8]) -> bool {
        self.as_name() == Some(n)
    }
    pub fn name(n: &[u8]) -> Object {
        Object::Name(Name::new(n))
    }
    pub fn array(v: Vec<Object>) -> Object {
        Object::Array(Arc::new(v))
    }
    pub fn dict(d: Dict) -> Object {
        Object::Dict(Arc::new(d))
    }
}
