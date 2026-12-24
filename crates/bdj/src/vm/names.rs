//! Interned names of classes and members.
//!
//! Grows with the distinct names in the constant pools of linked classes,
//! which `Limits::classes` and `Limits::disc_bytes` bound.

use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Name(u32);

#[derive(Clone, Debug, Default)]
pub(crate) struct Names {
    // Shared between copies of a machine until one of them adds a name.
    inner: Rc<Inner>,
}

#[derive(Clone, Debug, Default)]
struct Inner {
    texts: Vec<Rc<str>>,
    index: BTreeMap<Rc<str>, Name>,
}

impl Names {
    pub fn intern(&mut self, text: &str) -> Name {
        if let Some(name) = self.inner.index.get(text) {
            return *name;
        }
        let inner = Rc::make_mut(&mut self.inner);
        let name = Name(inner.texts.len() as u32);
        let text: Rc<str> = text.into();
        inner.texts.push(text.clone());
        inner.index.insert(text, name);
        name
    }

    pub fn find(&self, text: &str) -> Option<Name> {
        self.inner.index.get(text).copied()
    }

    pub fn text(&self, name: Name) -> Rc<str> {
        self.inner.texts.get(name.0 as usize).cloned().unwrap_or_else(|| "".into())
    }
}
