//! A small, cloneable typed extension map for HTTP messages.

use std::{
    any::{Any, TypeId},
    fmt,
};

use small_collections::SmallVec;

type CloneFn = fn(&dyn Any) -> Box<dyn Any + Send + Sync>;

type Entry = (TypeId, Box<dyn Any + Send + Sync>, CloneFn);

/// A map of typed values attached to an HTTP message.
///
/// Values must be `Clone + Send + Sync`. The map keeps a small number of
/// entries inline and preserves insertion order.
#[derive(Default)]
pub struct Extensions {
    entries: SmallVec<Entry, 2>,
}

impl Extensions {
    /// Creates an empty map.
    pub fn new() -> Self {
        Extensions::default()
    }

    /// Returns the number of stored values.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no values are stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Removes every value.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Inserts a value, returning the previous value of the same type.
    pub fn insert<T: Clone + Send + Sync + 'static>(&mut self, value: T) -> Option<T> {
        let type_id = TypeId::of::<T>();
        let previous = self.remove::<T>();
        self.entries.push((type_id, Box::new(value), clone_any::<T>));
        previous
    }

    /// Returns a shared reference to the value of type `T`.
    pub fn get<T: 'static>(&self) -> Option<&T> {
        let type_id = TypeId::of::<T>();
        for (id, value, _) in &self.entries {
            if *id == type_id {
                return value.downcast_ref::<T>();
            }
        }
        None
    }

    /// Returns a mutable reference to the value of type `T`.
    pub fn get_mut<T: 'static>(&mut self) -> Option<&mut T> {
        let type_id = TypeId::of::<T>();
        for (id, value, _) in &mut self.entries {
            if *id == type_id {
                return value.downcast_mut::<T>();
            }
        }
        None
    }

    /// Returns a mutable reference to the value of type `T`, inserting
    /// `default` when absent.
    pub fn get_or_insert_with<T: Clone + Send + Sync + 'static>(&mut self, default: impl FnOnce() -> T) -> &mut T {
        let type_id = TypeId::of::<T>();
        if let Some(index) = self.entries.iter().position(|(id, _, _)| *id == type_id) {
            return self.entries[index]
                .1
                .downcast_mut::<T>()
                .expect("extension type id matches value type");
        }
        self.entries.push((type_id, Box::new(default()), clone_any::<T>));
        self.entries
            .last_mut()
            .expect("just inserted")
            .1
            .downcast_mut::<T>()
            .expect("extension type id matches value type")
    }

    /// Removes and returns the value of type `T`.
    pub fn remove<T: 'static>(&mut self) -> Option<T> {
        let type_id = TypeId::of::<T>();
        let index = self.entries.iter().position(|(id, _, _)| *id == type_id)?;
        let (_, value, _) = self.entries.remove(index);
        value.downcast::<T>().ok().map(|value| *value)
    }
}

impl Clone for Extensions {
    fn clone(&self) -> Self {
        Extensions {
            entries: self
                .entries
                .iter()
                .map(|(id, value, clone)| (*id, clone(&**value), *clone))
                .collect(),
        }
    }
}

impl fmt::Debug for Extensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Extensions").field("len", &self.entries.len()).finish()
    }
}

fn clone_any<T: Any + Clone + Send + Sync>(value: &dyn Any) -> Box<dyn Any + Send + Sync> {
    Box::new(
        value
            .downcast_ref::<T>()
            .expect("extension type id matches value type")
            .clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct First(u32);

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Second(&'static str);

    #[test]
    fn insert_get_replace_remove() {
        let mut extensions = Extensions::new();
        assert_eq!(extensions.insert(First(1)), None);
        assert_eq!(extensions.get::<First>(), Some(&First(1)));
        assert_eq!(extensions.insert(First(2)), Some(First(1)));
        assert_eq!(extensions.get::<First>(), Some(&First(2)));
        assert_eq!(extensions.remove::<First>(), Some(First(2)));
        assert!(extensions.get::<First>().is_none());
    }

    #[test]
    fn multiple_types_and_clone() {
        let mut extensions = Extensions::new();
        extensions.insert(First(1));
        extensions.insert(Second("two"));
        let clone = extensions.clone();
        assert_eq!(clone.get::<First>(), Some(&First(1)));
        assert_eq!(clone.get::<Second>(), Some(&Second("two")));
    }

    #[test]
    fn get_or_insert_with_reuses_existing() {
        let mut extensions = Extensions::new();
        let value = extensions.get_or_insert_with(|| First(1));
        assert_eq!(value, &First(1));
        value.0 = 3;
        assert_eq!(extensions.get_or_insert_with(|| First(9)), &First(3));
    }
}
