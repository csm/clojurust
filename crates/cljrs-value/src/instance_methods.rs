//! The methods that belong to one `reify` instance.
//!
//! A `reify` method closes over the locals of the evaluation that made the
//! instance, so two instances of one `reify` form have different fns. The impl
//! table of a [`Protocol`] holds one fn per type tag and cannot tell them apart.

use std::sync::Arc;

use cljrs_gc::GcPtr;

use crate::{Protocol, Value};

/// One protocol method of a `reify` instance.
#[derive(Clone, Debug)]
pub struct InstanceMethod {
    pub protocol: GcPtr<Protocol>,
    pub name: Arc<str>,
    pub function: Value,
}

/// The method table of a `reify` instance. Copies of the instance (`with-meta`)
/// share one table, and the table never changes.
#[derive(Clone, Debug)]
pub struct InstanceMethods(Arc<[InstanceMethod]>);

impl InstanceMethods {
    pub fn new(methods: Vec<InstanceMethod>) -> Self {
        Self(methods.into())
    }

    /// Whether the `reify` form gave a method of `protocol`. Then the instance
    /// answers for the whole protocol: a method missing from the form is
    /// unimplemented, even when `Object` has an impl of it.
    pub fn implements(&self, protocol: &GcPtr<Protocol>) -> bool {
        self.0.iter().any(|m| GcPtr::ptr_eq(&m.protocol, protocol))
    }

    /// The instance's fn for `protocol`'s method `name`.
    pub fn get(&self, protocol: &GcPtr<Protocol>, name: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|m| &*m.name == name && GcPtr::ptr_eq(&m.protocol, protocol))
            .map(|m| &m.function)
    }

    /// The identity of the instance: equal for its copies, and different for
    /// every other instance.
    pub fn identity(&self) -> *const () {
        Arc::as_ptr(&self.0).cast()
    }
}

impl cljrs_gc::Trace for InstanceMethods {
    fn trace(&self, visitor: &mut cljrs_gc::MarkVisitor) {
        use cljrs_gc::GcVisitor as _;
        for method in self.0.iter() {
            visitor.visit(&method.protocol);
            method.function.trace(visitor);
        }
    }
}

impl Value {
    /// The methods this value carries itself, if it is a `reify` instance.
    pub fn instance_methods(&self) -> Option<&InstanceMethods> {
        match self.unwrap_meta() {
            Value::TypeInstance(ti) => ti.get().methods.as_ref(),
            _ => None,
        }
    }
}
