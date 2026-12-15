//! Storage for the single NTNT Array type. Packed snapshots share the original
//! Vec allocation; a write detaches it before changing any visible element.
use super::Value;
use std::{
    fmt,
    ops::{Index, Range},
    rc::Rc,
    sync::Arc,
};

thread_local! {
    // Value isn't Sync. Keep a reference-counted palette per interpreter thread,
    // so a borrowed element is tied to its array, not to a TLS callback.
    static INTEGERS: Rc<[Value]> = (0..=255).map(Value::Int).collect();
}

#[derive(Clone)]
pub struct Array {
    storage: Storage,
    // Only used by repeated `a = a + [...]`. A successful binary check covers
    // the whole prefix; arbitrary mutable access must invalidate that proof.
    checked_for_add: bool,
}

#[derive(Clone)]
enum Storage {
    Dense(Vec<Value>),
    Bytes {
        bytes: Arc<Vec<u8>>,
        integers: Rc<[Value]>,
    },
}

impl Array {
    pub(crate) fn packed(bytes: Arc<Vec<u8>>) -> Self {
        Self {
            storage: Storage::Bytes {
                bytes,
                integers: INTEGERS.with(Rc::clone),
            },
            checked_for_add: true,
        }
    }
    pub(crate) fn shared_bytes(&self) -> Option<&Arc<Vec<u8>>> {
        match &self.storage {
            Storage::Bytes { bytes, .. } => Some(bytes),
            _ => None,
        }
    }
    pub(crate) fn is_byte_list(&self) -> bool {
        self.dense_values()
            .is_none_or(|v| v.iter().all(|v| byte(v).is_some()))
    }
    /// Borrow packed data, or validate a dense list before allocating its bytes.
    pub(crate) fn checked_bytes(&self) -> Option<std::borrow::Cow<'_, [u8]>> {
        match &self.storage {
            Storage::Bytes { bytes, .. } => Some(std::borrow::Cow::Borrowed(bytes)),
            Storage::Dense(v) if self.is_byte_list() => Some(std::borrow::Cow::Owned(
                v.iter().map(|v| byte(v).expect("validated byte")).collect(),
            )),
            Storage::Dense(_) => None,
        }
    }
    pub(crate) fn dense_values(&self) -> Option<&[Value]> {
        match &self.storage {
            Storage::Dense(v) => Some(v),
            _ => None,
        }
    }
    pub fn len(&self) -> usize {
        match &self.storage {
            Storage::Dense(v) => v.len(),
            Storage::Bytes { bytes, .. } => bytes.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, i: usize) -> Option<&Value> {
        match &self.storage {
            Storage::Dense(v) => v.get(i),
            Storage::Bytes { bytes, integers } => bytes.get(i).map(|b| &integers[*b as usize]),
        }
    }
    pub fn first(&self) -> Option<&Value> {
        self.get(0)
    }
    pub fn last(&self) -> Option<&Value> {
        self.get(self.len().checked_sub(1)?)
    }
    pub fn to_vec(&self) -> Vec<Value> {
        self.iter().cloned().collect()
    }
    pub fn iter(&self) -> ArrayIter<'_> {
        self.into_iter()
    }
    pub(crate) fn slice(&self, range: Range<usize>) -> Self {
        match &self.storage {
            Storage::Dense(v) => Self::from(v[range].to_vec()),
            Storage::Bytes { bytes, .. } => Self::packed(Arc::new(bytes[range].to_vec())),
        }
    }
    pub(crate) fn make_dense(&mut self) -> &mut Vec<Value> {
        self.checked_for_add = false;
        if let Storage::Bytes { bytes, .. } = &self.storage {
            self.storage = Storage::Dense(bytes.iter().map(|&b| Value::Int(b.into())).collect());
        }
        match &mut self.storage {
            Storage::Dense(v) => v,
            _ => unreachable!(),
        }
    }
    pub(crate) fn set(&mut self, i: usize, value: Value) {
        if let (Storage::Bytes { bytes, .. }, Some(b)) = (&mut self.storage, byte(&value)) {
            Arc::make_mut(bytes)[i] = b;
        } else {
            self.make_dense()[i] = value;
        }
    }
    pub(crate) fn push(&mut self, value: Value) {
        if let (Storage::Bytes { bytes, .. }, Some(b)) = (&mut self.storage, byte(&value)) {
            Arc::make_mut(bytes).push(b);
        } else {
            self.make_dense().push(value);
        }
    }
    pub(crate) fn pop(&mut self) -> Option<Value> {
        match &mut self.storage {
            Storage::Dense(v) => v.pop(),
            Storage::Bytes { bytes, .. } => {
                Arc::make_mut(bytes).pop().map(|b| Value::Int(b.into()))
            }
        }
    }
    pub(crate) fn reverse(&mut self) {
        match &mut self.storage {
            Storage::Dense(v) => v.reverse(),
            Storage::Bytes { bytes, .. } => Arc::make_mut(bytes).reverse(),
        }
    }
    pub(crate) fn sort_by(&mut self, mut cmp: impl FnMut(&Value, &Value) -> std::cmp::Ordering) {
        match &mut self.storage {
            Storage::Dense(v) => v.sort_by(cmp),
            Storage::Bytes { bytes, integers } => Arc::make_mut(bytes)
                .sort_by(|a, b| cmp(&integers[*a as usize], &integers[*b as usize])),
        }
    }
    pub(super) fn clean_for_add(&mut self) -> bool {
        if !self.checked_for_add {
            self.checked_for_add = !self
                .dense_values()
                .is_some_and(|items| items.iter().any(Value::contains_secret));
        }
        self.checked_for_add
    }

    pub(crate) fn concat(&mut self, other: Self) {
        if self.is_empty() {
            *self = other;
            return;
        }
        if other.is_empty() {
            return;
        }
        self.checked_for_add &= other.checked_for_add;
        match (&mut self.storage, other.storage) {
            (Storage::Dense(left), Storage::Dense(right)) => left.extend(right),
            (Storage::Bytes { bytes, .. }, Storage::Bytes { bytes: right, .. }) => {
                Arc::make_mut(bytes).extend_from_slice(&right);
            }
            (Storage::Bytes { .. }, Storage::Dense(right)) => {
                for item in right {
                    self.push(item);
                }
            }
            (Storage::Dense(left), Storage::Bytes { bytes, .. }) => {
                if let Some(mut joined) = left.iter().map(byte).collect::<Option<Vec<_>>>() {
                    joined.extend_from_slice(&bytes);
                    *self = Self::packed(Arc::new(joined));
                } else {
                    left.extend(bytes.iter().map(|&b| Value::Int(b.into())));
                }
            }
        }
    }
}

fn byte(value: &Value) -> Option<u8> {
    if let Value::Int(n) = value {
        u8::try_from(*n).ok()
    } else {
        None
    }
}

impl From<Vec<Value>> for Array {
    fn from(v: Vec<Value>) -> Self {
        Self {
            checked_for_add: v.is_empty(),
            storage: Storage::Dense(v),
        }
    }
}
impl FromIterator<Value> for Array {
    fn from_iter<T: IntoIterator<Item = Value>>(it: T) -> Self {
        Self::from(it.into_iter().collect::<Vec<_>>())
    }
}
impl Index<usize> for Array {
    type Output = Value;
    fn index(&self, i: usize) -> &Value {
        self.get(i).expect("array index out of bounds")
    }
}
impl fmt::Debug for Array {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self).finish()
    }
}

pub struct ArrayIter<'a> {
    array: &'a Array,
    indices: Range<usize>,
}
impl<'a> Iterator for ArrayIter<'a> {
    type Item = &'a Value;
    fn next(&mut self) -> Option<Self::Item> {
        self.indices.next().map(|i| &self.array[i])
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.indices.size_hint()
    }
}
impl DoubleEndedIterator for ArrayIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.indices.next_back().map(|i| &self.array[i])
    }
}
impl ExactSizeIterator for ArrayIter<'_> {}
impl<'a> IntoIterator for &'a Array {
    type Item = &'a Value;
    type IntoIter = ArrayIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        ArrayIter {
            array: self,
            indices: 0..self.len(),
        }
    }
}
impl IntoIterator for Array {
    type Item = Value;
    type IntoIter = Box<dyn DoubleEndedIterator<Item = Value>>;
    fn into_iter(self) -> Self::IntoIter {
        match self.storage {
            Storage::Dense(v) => Box::new(v.into_iter()),
            Storage::Bytes { bytes, .. } => {
                Box::new((0..bytes.len()).map(move |i| Value::Int(bytes[i].into())))
            }
        }
    }
}
