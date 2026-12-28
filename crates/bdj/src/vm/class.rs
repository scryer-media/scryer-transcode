//! Linked classes: disc classes, platform classes and arrays.
//!
//! The class table grows as classes are first used and is bounded by
//! `Limits::classes`. An application that restarts gets a new loader and
//! links its classes again; classes of ended applications stay, so the
//! bound also covers restarts. What a class and its decoded code take is
//! counted with the heap.

use super::Vm;
use super::flow::{Exc, Flow, Invocation, Outcome, Then, raise};
use super::heap::{Held, Jars, Object, Payload};
use super::names::Name;
use super::thread::{State, ThreadId};
use super::value::{Map, NULL, Ref, Value};
use crate::classfile::{ACC_ABSTRACT, ACC_INTERFACE, ACC_NATIVE, ACC_STATIC, ClassFile, Constant, Kind, Signature, field_kind};
use crate::code::Code;
use crate::error::{BdjError, ClassFault, CodeFault};
use crate::jar::Jar;
use crate::limits::LimitKind;
use crate::platform::{self, NativeFn, Shape};
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ClassId(pub u32);

/// A class loader; 0 is the platform's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct LoaderId(pub u32);

/// The class path of one application instance.
#[derive(Clone, Debug, Default)]
pub(crate) struct Loader {
    pub path: Vec<PathEntry>,
}

/// A directory inside a JAR, empty or ending in `/`.
#[derive(Clone, Debug)]
pub(crate) struct PathEntry {
    pub name: Rc<str>,
    pub jar: Rc<Jar>,
    pub prefix: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Element {
    Primitive(Kind),
    Class(ClassId),
}

#[derive(Debug)]
pub(crate) struct DiscClass {
    pub file: ClassFile,
    pub methods: Map<(Name, Name), u32>,
}

#[derive(Clone, Debug)]
pub(crate) enum Origin {
    Disc(Rc<DiscClass>),
    Platform(&'static Shape),
    /// A platform class this player has no description of: its members do
    /// nothing and are counted.
    Unknown,
    Array(Element),
    Primitive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InitState {
    Linked,
    Running(ThreadId),
    Ready,
    Failed,
}

/// A resolved constant pool entry.
#[derive(Clone, Debug)]
pub(crate) enum Link {
    Open,
    Text(Ref),
    Class(ClassId),
    Static(ClassId, u32),
    Field(u32),
    /// A platform field this player does not have, with its default.
    MissingField(Kind),
    Call(Rc<Call>),
}

#[derive(Debug)]
pub(crate) struct Call {
    pub owner: ClassId,
    pub name: Name,
    pub descriptor: Name,
    pub arguments: usize,
    pub result: Option<Kind>,
}

#[derive(Clone, Debug)]
pub(crate) struct Class {
    pub name: Name,
    pub text: Rc<str>,
    pub loader: LoaderId,
    pub superclass: Option<ClassId>,
    pub interfaces: Vec<ClassId>,
    /// The names of this class and everything it extends or implements,
    /// sorted. Two applications that share an object each have their own
    /// copy of its interfaces, so subtypes are compared by name.
    pub ancestry: Rc<[Name]>,
    pub origin: Origin,
    pub is_interface: bool,
    pub is_abstract: bool,
    pub init: InitState,
    pub statics: Vec<(Name, Value)>,
    /// Every instance field, inherited ones first.
    pub fields: Rc<[(Name, Kind)]>,
    pub pool: Rc<Vec<Link>>,
    pub codes: Rc<Vec<Option<Rc<Code>>>>,
    pub mirror: Ref,
    /// Memory behind it that copies of the machine share.
    pub shared: u64,
}

/// The body a call runs.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Target {
    Java {
        class: ClassId,
        method: u32,
    },
    Native(NativeFn),
    /// A platform member that does not exist here.
    Missing {
        class: ClassId,
        name: Name,
        descriptor: Name,
    },
    /// A platform constructor that has nothing to do.
    Nothing,
}

/// A chain of superclasses longer than this is taken for damage.
const MAX_ANCESTORS: usize = 256;

/// The most dimensions an array has, as in a real class file.
const MAX_DIMENSIONS: usize = 255;

/// What a class takes in the tables of each copy of the machine.
const CLASS_BYTES: u64 = size_of::<Class>() as u64 + 32;

/// What a method found once takes.
const TARGET_BYTES: usize = size_of::<(ClassId, Name, Name, Target)>() + 8;

pub(crate) fn default_value(kind: Kind) -> Value {
    match kind {
        Kind::Boolean | Kind::Byte | Kind::Char | Kind::Short | Kind::Int => Value::Int(0),
        Kind::Long => Value::Long(0),
        Kind::Float => Value::Float(0.0),
        Kind::Double => Value::Double(0.0),
        Kind::Reference => NULL,
    }
}

fn primitive_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Boolean => "boolean",
        Kind::Byte => "byte",
        Kind::Char => "char",
        Kind::Short => "short",
        Kind::Int => "int",
        Kind::Long => "long",
        Kind::Float => "float",
        Kind::Double => "double",
        Kind::Reference => "void",
    }
}

fn letter(kind: Kind) -> &'static str {
    match kind {
        Kind::Boolean => "Z",
        Kind::Byte => "B",
        Kind::Char => "C",
        Kind::Short => "S",
        Kind::Int => "I",
        Kind::Long => "J",
        Kind::Float => "F",
        Kind::Double => "D",
        Kind::Reference => "Ljava/lang/Object;",
    }
}

impl Vm {
    pub fn class(&self, id: ClassId) -> &Class {
        // Every id comes from `add_class`, so the first class is never used.
        self.classes.get(id.0 as usize).unwrap_or(&self.no_class)
    }

    pub fn class_mut(&mut self, id: ClassId) -> &mut Class {
        self.classes.get_mut(id.0 as usize).unwrap_or(&mut self.no_class)
    }

    fn add_class(&mut self, class: Class) -> Result<ClassId, BdjError> {
        if self.classes.len() >= self.limits.classes {
            return Err(BdjError::Limit { which: LimitKind::Classes });
        }
        let id = ClassId(self.classes.len() as u32);
        self.heap.grow(CLASS_BYTES, &self.limits).map_err(|which| BdjError::Limit { which })?;
        self.heap.grow_shared(class.shared, &self.limits).map_err(|which| BdjError::Limit { which })?;
        self.class_index.insert((class.loader, class.name), id);
        self.classes.push(class);
        Ok(id)
    }

    /// Counts memory a class holds from now on.
    fn hold(&mut self, class: ClassId, bytes: usize) -> Outcome<()> {
        let class = self.class_mut(class);
        class.shared = class.shared.saturating_add(bytes as u64);
        Ok(self.heap.grow_shared(bytes as u64, &self.limits)?)
    }

    /// Interns a name disc code chose, which stays for the whole run.
    pub fn intern(&mut self, text: &str) -> Outcome<Name> {
        let before = self.names.bytes();
        let name = self.names.intern(text);
        self.heap.grow_shared(self.names.bytes() - before, &self.limits)?;
        Ok(name)
    }

    /// What the class tables take.
    pub(super) fn classes_held(&self) -> Held {
        let statics: usize = self.classes.iter().map(|class| class.statics.capacity()).sum();
        let own = self.classes.len() as u64 * CLASS_BYTES + (statics * size_of::<(Name, Value)>() + self.targets.capacity() * TARGET_BYTES) as u64;
        let mut held = Held { own, shared: self.names.bytes(), jars: Jars::new() };
        for class in &self.classes {
            held.shared = held.shared.saturating_add(class.shared);
        }
        for loader in &self.loaders {
            for entry in &loader.path {
                held.own += (size_of::<PathEntry>() + entry.prefix.capacity()) as u64;
                held.jars.insert(Rc::as_ptr(&entry.jar), entry.jar.bytes() as u64);
            }
        }
        held
    }

    pub fn is_subclass(&self, class: ClassId, of: Name) -> bool {
        self.class(class).ancestry.binary_search(&of).is_ok()
    }

    /// Finds or links a class as disc code names it in its constant pool.
    /// A platform class this player does not know becomes an empty one.
    pub fn load(&mut self, loader: LoaderId, name: &str) -> Outcome<ClassId> {
        match self.lookup(loader, name)? {
            Some(id) => Ok(id),
            None if platform::is_platform_name(name) => {
                self.record.missing(name, "");
                let parent = if name.ends_with("Exception") {
                    "java/lang/Exception"
                } else if name.ends_with("Error") {
                    "java/lang/Error"
                } else {
                    "java/lang/Object"
                };
                let parent = self.load(LoaderId(0), parent)?;
                let id = self.link(LoaderId(0), name, Some(parent), Vec::new(), Origin::Unknown, Vec::new())?;
                Ok(id)
            }
            None => raise(Exc::NoClassDefinition, name),
        }
    }

    /// Finds or links a class, `None` when neither the platform nor the
    /// loader's class path has it.
    pub fn lookup(&mut self, loader: LoaderId, name: &str) -> Outcome<Option<ClassId>> {
        if let Some(known) = self.names.find(name) {
            for loader in [LoaderId(0), loader] {
                if let Some(id) = self.class_index.get(&(loader, known)) {
                    return Ok(Some(*id));
                }
            }
        }
        if let Some(element) = name.strip_prefix('[') {
            return self.link_array(loader, name, element);
        }
        if let Some(shape) = platform::shape(name) {
            let parent = if shape.parent.is_empty() { None } else { Some(self.load(LoaderId(0), shape.parent)?) };
            let mut interfaces = Vec::with_capacity(shape.interfaces.len());
            for interface in &shape.interfaces {
                interfaces.push(self.load(LoaderId(0), interface)?);
            }
            let fields = shape.fields.iter().map(|(field, descriptor)| (self.names.intern(field), field_kind(descriptor))).collect();
            return self.link(LoaderId(0), name, parent, interfaces, Origin::Platform(shape), fields).map(Some);
        }
        if platform::is_platform_name(name) {
            return Ok(None);
        }
        let Some(data) = self.class_bytes(loader, name)? else { return Ok(None) };
        self.link_disc_class(loader, name, &data).map(Some)
    }

    fn class_bytes(&mut self, loader: LoaderId, name: &str) -> Outcome<Option<Vec<u8>>> {
        let path = self.loaders.get(loader.0 as usize).map(|loader| loader.path.clone()).unwrap_or_default();
        for entry in &path {
            if let Some(data) = self.unpack(&entry.jar, &entry.name, &format!("{}{name}.class", entry.prefix))? {
                return Ok(Some(data));
            }
        }
        Ok(None)
    }

    fn link_disc_class(&mut self, loader: LoaderId, name: &str, data: &[u8]) -> Outcome<ClassId> {
        let damaged = |fault: ClassFault| Flow::from(BdjError::MalformedClass { class: name.to_string(), fault });
        let file = ClassFile::parse(data).map_err(damaged)?;
        self.charge(data.len() / 16);
        if &*file.name != name {
            return Err(damaged(ClassFault::NameMismatch));
        }
        if self.linking.len() > MAX_ANCESTORS || self.linking.iter().any(|other| &**other == name) {
            return Err(damaged(ClassFault::Hierarchy));
        }
        self.linking.push(file.name.clone());
        let ancestors = self.link_ancestors(loader, &file);
        self.linking.pop();
        let (parent, interfaces) = ancestors?;
        let mut fields = Vec::new();
        let mut statics = Vec::new();
        for field in &file.fields {
            let field_name = self.intern(&field.name)?;
            let kind = field_kind(&field.descriptor);
            if field.access & ACC_STATIC == 0 {
                fields.push((field_name, kind));
            } else {
                let value = match field.constant.and_then(|index| file.constant(index)) {
                    Some(Constant::Int(value)) => Value::Int(*value),
                    Some(Constant::Long(value)) => Value::Long(*value),
                    Some(Constant::Float(value)) => Value::Float(*value),
                    Some(Constant::Double(value)) => Value::Double(*value),
                    Some(Constant::String(index)) => {
                        let units = file.text_units(*index).map_err(damaged)?;
                        Value::Ref(self.intern_units(units)?)
                    }
                    _ => default_value(kind),
                };
                statics.push((field_name, value));
            }
        }
        let mut methods = Map::default();
        for (index, method) in file.methods.iter().enumerate() {
            methods.insert((self.intern(&method.name)?, self.intern(&method.descriptor)?), index as u32);
        }
        let (access, pool, codes) = (file.access, file.pool.len(), file.methods.len());
        let bytes = file.bytes + pool * size_of::<Link>() + codes * size_of::<Option<Rc<Code>>>() + methods.capacity() * 16;
        let id = self.link(loader, name, parent, interfaces, Origin::Disc(Rc::new(DiscClass { file, methods })), fields)?;
        let class = self.class_mut(id);
        class.statics = statics;
        class.is_interface = access & ACC_INTERFACE != 0;
        class.is_abstract = access & (ACC_ABSTRACT | ACC_INTERFACE) != 0;
        class.init = InitState::Linked;
        class.pool = Rc::new(vec![Link::Open; pool]);
        class.codes = Rc::new(vec![None; codes]);
        self.hold(id, bytes)?;
        Ok(id)
    }

    fn link_ancestors(&mut self, loader: LoaderId, file: &ClassFile) -> Outcome<(Option<ClassId>, Vec<ClassId>)> {
        let parent = match &file.superclass {
            Some(parent) => Some(self.load(loader, parent)?),
            None => None,
        };
        let mut interfaces = Vec::with_capacity(file.interfaces.len());
        for interface in &file.interfaces {
            interfaces.push(self.load(loader, interface)?);
        }
        Ok((parent, interfaces))
    }

    fn link(
        &mut self,
        loader: LoaderId,
        name: &str,
        superclass: Option<ClassId>,
        interfaces: Vec<ClassId>,
        origin: Origin,
        own: Vec<(Name, Kind)>,
    ) -> Outcome<ClassId> {
        let interned = self.intern(name)?;
        let mut ancestry = vec![interned];
        let mut fields = Vec::new();
        if let Some(parent) = superclass {
            fields.extend_from_slice(&self.class(parent).fields);
        }
        for ancestor in superclass.iter().chain(&interfaces) {
            ancestry.extend_from_slice(&self.class(*ancestor).ancestry);
        }
        ancestry.sort_unstable();
        ancestry.dedup();
        if ancestry.len() > MAX_ANCESTORS * 16 {
            return Err(BdjError::MalformedClass { class: name.to_string(), fault: ClassFault::Hierarchy }.into());
        }
        fields.extend(own);
        let shared = (name.len() + ancestry.len() * size_of::<Name>() + fields.len() * size_of::<(Name, Kind)>()) as u64;
        let is_interface = matches!(&origin, Origin::Platform(shape) if shape.interface);
        let class = Class {
            name: interned,
            text: name.into(),
            loader,
            superclass,
            interfaces,
            ancestry: ancestry.into(),
            origin,
            is_interface,
            is_abstract: is_interface,
            init: InitState::Ready,
            statics: Vec::new(),
            fields: fields.into(),
            pool: Rc::default(),
            codes: Rc::default(),
            mirror: Ref::NULL,
            shared,
        };
        Ok(self.add_class(class)?)
    }

    fn link_array(&mut self, loader: LoaderId, name: &str, element: &str) -> Outcome<Option<ClassId>> {
        let object = self.load(LoaderId(0), "java/lang/Object")?;
        let interfaces = vec![self.load(LoaderId(0), "java/lang/Cloneable")?, self.load(LoaderId(0), "java/io/Serializable")?];
        // An element that is an array itself is written without `L`, so each
        // level takes one `[` and their number bounds this recursion.
        if name.bytes().take_while(|byte| *byte == b'[').count() > MAX_DIMENSIONS {
            return Ok(None);
        }
        let (element, home) = match element.as_bytes().first() {
            Some(b'[' | b'L') => {
                let inner = element.strip_prefix('L').and_then(|rest| rest.strip_suffix(';')).unwrap_or(element);
                if inner.starts_with('[') != element.starts_with('[') {
                    return Ok(None);
                }
                let id = self.load(loader, inner)?;
                (Element::Class(id), self.class(id).loader)
            }
            Some(b'Z' | b'B' | b'C' | b'S' | b'I' | b'J' | b'F' | b'D') if element.len() == 1 => (Element::Primitive(field_kind(element)), LoaderId(0)),
            _ => return Ok(None),
        };
        let id = self.link(home, name, Some(object), interfaces, Origin::Array(element), Vec::new())?;
        if let Element::Class(element) = element {
            // `X[]` is a `Y[]` for everything an X is.
            let mut ancestry = self.class(id).ancestry.to_vec();
            for ancestor in self.class(element).ancestry.clone().iter() {
                let text = self.names.text(*ancestor);
                let array = if text.starts_with('[') { format!("[{text}") } else { format!("[L{text};") };
                self.work(array.len() / 16)?;
                ancestry.push(self.intern(&array)?);
            }
            ancestry.sort_unstable();
            ancestry.dedup();
            let bytes = ancestry.len() * size_of::<Name>();
            self.class_mut(id).ancestry = ancestry.into();
            self.hold(id, bytes)?;
        }
        Ok(Some(id))
    }

    pub fn array_class(&mut self, element: ClassId) -> Outcome<ClassId> {
        let class = self.class(element);
        let name = match &class.origin {
            Origin::Primitive => return raise(Exc::IllegalArgument, "array of a primitive type"),
            _ if class.text.starts_with('[') => format!("[{}", class.text),
            _ => format!("[L{};", class.text),
        };
        let loader = class.loader;
        self.load(loader, &name)
    }

    pub fn new_array(&mut self, kind: Kind, length: i32) -> Outcome<Ref> {
        let width = match kind {
            Kind::Boolean | Kind::Byte => 1,
            Kind::Char | Kind::Short => 2,
            Kind::Int | Kind::Float | Kind::Reference => 4,
            Kind::Long | Kind::Double => 8,
        };
        let length = self.array_size(length, width)?;
        let payload = match kind {
            Kind::Boolean | Kind::Byte => Payload::Bytes(vec![0; length]),
            Kind::Char => Payload::Chars(vec![0; length]),
            Kind::Short => Payload::Shorts(vec![0; length]),
            Kind::Int => Payload::Ints(vec![0; length]),
            Kind::Long => Payload::Longs(vec![0; length]),
            Kind::Float => Payload::Floats(vec![0.0; length]),
            Kind::Double => Payload::Doubles(vec![0.0; length]),
            Kind::Reference => Payload::Refs(vec![Ref::NULL; length]),
        };
        let class = self.load(LoaderId(0), &format!("[{}", letter(kind)))?;
        self.allocate(class, payload)
    }

    pub fn new_object_array(&mut self, element: ClassId, length: i32) -> Outcome<Ref> {
        let length = self.array_size(length, size_of::<Ref>())?;
        let class = self.array_class(element)?;
        self.allocate(class, Payload::Refs(vec![Ref::NULL; length]))
    }

    /// Checks a length before anything is allocated for it, with the bytes
    /// one element takes.
    pub fn array_size(&mut self, length: i32, width: usize) -> Outcome<usize> {
        let Ok(length) = usize::try_from(length) else { return raise(Exc::NegativeArraySize, length.to_string()) };
        if length > self.limits.array_elements {
            return Err(LimitKind::ArrayElements.into());
        }
        if self.heap.bytes().saturating_add((length * width) as u64) > self.limits.heap_bytes {
            return Err(LimitKind::HeapBytes.into());
        }
        self.charge(length / 64);
        Ok(length)
    }

    pub fn allocate(&mut self, class: ClassId, payload: Payload) -> Outcome<Ref> {
        let fields = self.class(class).fields.iter().map(|(_, kind)| default_value(*kind)).collect();
        Ok(self.heap.insert(Object { class, fields, payload }, &self.limits)?)
    }

    /// A new object of any class, with the state its platform ancestor needs.
    pub fn instantiate(&mut self, class: ClassId) -> Outcome<Ref> {
        let mut at = Some(class);
        let mut payload = Payload::None;
        while let Some(id) = at {
            let class = self.class(id);
            if let Origin::Platform(shape) = &class.origin
                && let Some(make) = shape.payload
            {
                payload = make();
                break;
            }
            at = class.superclass;
        }
        self.allocate(class, payload)
    }

    /// The nearest class of the chain the disc did not define.
    pub fn platform_ancestor(&self, class: ClassId) -> ClassId {
        let mut at = class;
        while let Origin::Disc(_) = self.class(at).origin {
            match self.class(at).superclass {
                Some(parent) => at = parent,
                None => break,
            }
        }
        at
    }

    /// Makes sure a class ran its static initializer. When it has not, the
    /// initializer's frames are pushed and the caller must run again.
    pub fn initialize(&mut self, id: ClassId) -> Outcome<()> {
        match self.class(id).init {
            InitState::Ready => return Ok(()),
            InitState::Running(thread) if thread == self.current.id => return Ok(()),
            InitState::Running(_) => {
                if self.nested > 0 {
                    return Ok(());
                }
                self.current.state = State::Initializing(id);
                return Err(Flow::Park);
            }
            InitState::Failed => return raise(Exc::NoClassDefinition, self.class(id).text.to_string()),
            InitState::Linked => {}
        }
        // Superclasses first: the frame pushed last runs first.
        let mut waiting = Vec::new();
        let mut at = Some(id);
        while let Some(class) = at {
            if self.class(class).init != InitState::Linked {
                break;
            }
            waiting.push(class);
            at = self.class(class).superclass;
        }
        let thread = self.current.id;
        let (name, descriptor) = (self.names.intern("<clinit>"), self.names.intern("()V"));
        let mut pushed = false;
        for class in waiting {
            let method = match &self.class(class).origin {
                Origin::Disc(disc) => disc.methods.get(&(name, descriptor)).copied(),
                Origin::Platform(_) | Origin::Unknown | Origin::Array(_) | Origin::Primitive => None,
            };
            match method {
                Some(method) => {
                    self.class_mut(class).init = InitState::Running(thread);
                    self.push_frame(class, method, &[], Then::Initialized(class))?;
                    pushed = true;
                }
                None => self.class_mut(class).init = InitState::Ready,
            }
        }
        if pushed { Err(Flow::Retry) } else { Ok(()) }
    }

    /// The code of a disc method, decoded on first use.
    pub fn code(&mut self, class: ClassId, method: u32) -> Outcome<Rc<Code>> {
        if let Some(Some(code)) = self.class(class).codes.get(method as usize) {
            return Ok(code.clone());
        }
        let Origin::Disc(disc) = self.class(class).origin.clone() else { return Err(CodeFault::BadConstant.into()) };
        let Some(declared) = disc.file.methods.get(method as usize) else { return Err(CodeFault::BadConstant.into()) };
        let Some(body) = &declared.body else {
            if declared.access & (ACC_ABSTRACT | ACC_NATIVE) != 0 {
                return raise(Exc::NoSuchMethodError, format!("{}.{} has no body", disc.file.name, declared.name));
            }
            return Err(BdjError::MalformedClass { class: disc.file.name.to_string(), fault: ClassFault::MissingCode }.into());
        };
        let code = Code::decode(body).map_err(|(instruction, fault)| {
            Flow::from(BdjError::MalformedCode { class: disc.file.name.to_string(), method: declared.name.to_string(), instruction, fault })
        })?;
        let code = Rc::new(code);
        if let Some(slot) = Rc::make_mut(&mut self.class_mut(class).codes).get_mut(method as usize) {
            *slot = Some(code.clone());
        }
        self.charge(code.ops.len());
        self.hold(class, code.bytes())?;
        Ok(code)
    }

    /// The method a class runs for a name, itself or an ancestor's.
    pub fn find_method(&mut self, class: ClassId, name: Name, descriptor: Name) -> Outcome<Target> {
        if let Some(target) = self.targets.get(&(class, name, descriptor)) {
            return Ok(*target);
        }
        let target = self.search_method(class, name, descriptor)?;
        self.grow(TARGET_BYTES)?;
        self.targets.insert((class, name, descriptor), target);
        Ok(target)
    }

    fn search_method(&mut self, class: ClassId, name: Name, descriptor: Name) -> Outcome<Target> {
        let (method, signature) = (self.names.text(name), self.names.text(descriptor));
        let mut platform = None;
        let mut at = Some(class);
        while let Some(id) = at {
            let here = self.class(id);
            match &here.origin {
                Origin::Disc(disc) => {
                    if let Some(index) = disc.methods.get(&(name, descriptor))
                        && disc.file.methods.get(*index as usize).is_some_and(|method| method.access & ACC_ABSTRACT == 0)
                    {
                        return Ok(Target::Java { class: id, method: *index });
                    }
                }
                Origin::Platform(shape) => {
                    platform = platform.or(Some(id));
                    if let Some(native) = shape.native(&method, &signature) {
                        return Ok(Target::Native(native));
                    }
                }
                Origin::Unknown | Origin::Array(_) | Origin::Primitive => platform = platform.or(Some(id)),
            }
            // A constructor of `Object` is no substitute for one that is
            // not described.
            at = here.superclass.filter(|_| &*method != "<init>" || !matches!(&here.origin, Origin::Platform(shape) if shape.payload.is_some()));
        }
        let ancestry = self.class(class).ancestry.clone();
        for ancestor in ancestry.iter() {
            if let Some(native) =
                platform::shape(&self.names.text(*ancestor)).filter(|shape| shape.interface).and_then(|shape| shape.native(&method, &signature))
            {
                return Ok(Target::Native(native));
            }
        }
        let owner = platform.unwrap_or(class);
        if &*method == "<init>" && signature.starts_with("()") {
            return Ok(Target::Nothing);
        }
        Ok(Target::Missing { class: owner, name, descriptor })
    }

    /// The disc's own override of a method, when the object's class has one.
    pub fn disc_method(&mut self, receiver: Ref, name: &str, descriptor: &str) -> Outcome<Option<Target>> {
        let Some(class) = self.heap.get(receiver).map(|object| object.class) else { return Ok(None) };
        let (name, descriptor) = (self.names.intern(name), self.names.intern(descriptor));
        let target = self.find_method(class, name, descriptor)?;
        Ok(if let Target::Java { .. } = target { Some(target) } else { None })
    }

    /// Asks for a method of an object to run in place of the platform call.
    pub fn tail_call(&mut self, receiver: Ref, name: &str, descriptor: &str, arguments: &[Value], then: Then) -> Flow {
        let Some(class) = self.heap.get(receiver).map(|object| object.class) else { return Flow::Raise(Exc::NullPointer, String::new()) };
        let (name, descriptor) = (self.names.intern(name), self.names.intern(descriptor));
        match self.find_method(class, name, descriptor) {
            Ok(target) => {
                let arguments = std::iter::once(Value::Ref(receiver)).chain(arguments.iter().copied()).collect();
                Flow::Invoke(Box::new(Invocation { target, arguments, then }))
            }
            Err(flow) => flow,
        }
    }

    pub fn signature(&self, descriptor: Name) -> Outcome<Signature> {
        Signature::parse(&self.names.text(descriptor)).ok_or(Flow::Fault(CodeFault::BadConstant))
    }

    pub fn link_at(&self, class: ClassId, index: u16) -> Link {
        self.class(class).pool.get(usize::from(index)).cloned().unwrap_or(Link::Open)
    }

    pub fn set_link(&mut self, class: ClassId, index: u16, link: Link) {
        if let Some(slot) = Rc::make_mut(&mut self.class_mut(class).pool).get_mut(usize::from(index)) {
            *slot = link;
        }
    }

    pub fn file(&self, class: ClassId) -> Outcome<Rc<DiscClass>> {
        match &self.class(class).origin {
            Origin::Disc(disc) => Ok(disc.clone()),
            Origin::Platform(_) | Origin::Unknown | Origin::Array(_) | Origin::Primitive => Err(CodeFault::BadConstant.into()),
        }
    }

    pub fn resolve_class(&mut self, class: ClassId, index: u16) -> Outcome<ClassId> {
        if let Some(Link::Class(id)) = self.class(class).pool.get(usize::from(index)) {
            return Ok(*id);
        }
        let name = self.file(class)?.file.class_name(index).map_err(|_| CodeFault::BadConstant)?;
        let loader = self.class(class).loader;
        let id = self.load(loader, &name)?;
        self.set_link(class, index, Link::Class(id));
        Ok(id)
    }

    pub fn resolve_call(&mut self, class: ClassId, index: u16) -> Outcome<Rc<Call>> {
        if let Some(Link::Call(call)) = self.class(class).pool.get(usize::from(index)) {
            return Ok(call.clone());
        }
        let (owner, name, descriptor) = self.file(class)?.file.member_ref(index).map_err(|_| CodeFault::BadConstant)?;
        let signature = Signature::parse(&descriptor).ok_or(CodeFault::BadConstant)?;
        let loader = self.class(class).loader;
        let owner = self.load(loader, &owner)?;
        let call = Rc::new(Call {
            owner,
            name: self.intern(&name)?,
            descriptor: self.intern(&descriptor)?,
            arguments: signature.arguments.len(),
            result: signature.result,
        });
        self.set_link(class, index, Link::Call(call.clone()));
        self.hold(class, size_of::<Call>())?;
        Ok(call)
    }

    pub fn resolve_field(&mut self, class: ClassId, index: u16, is_static: bool) -> Outcome<Link> {
        match self.class(class).pool.get(usize::from(index)) {
            Some(link @ (Link::Static(..) | Link::Field(_) | Link::MissingField(_))) => return Ok(link.clone()),
            Some(Link::Open | Link::Text(_) | Link::Class(_) | Link::Call(_)) | None => {}
        }
        let (owner_name, name, descriptor) = self.file(class)?.file.member_ref(index).map_err(|_| CodeFault::BadConstant)?;
        let loader = self.class(class).loader;
        let owner = self.load(loader, &owner_name)?;
        let field = self.intern(&name)?;
        let link = if is_static {
            match self.find_static(owner, field)? {
                Some((home, slot)) => Link::Static(home, slot),
                None => {
                    self.record.missing(&owner_name, &name);
                    Link::MissingField(field_kind(&descriptor))
                }
            }
        } else {
            // The last match is the most derived one, as Java resolves it.
            match self.class(owner).fields.iter().rposition(|(other, _)| *other == field) {
                Some(slot) => Link::Field(slot as u32),
                None => {
                    self.record.missing(&owner_name, &name);
                    Link::MissingField(field_kind(&descriptor))
                }
            }
        };
        self.set_link(class, index, link.clone());
        Ok(link)
    }

    fn find_static(&mut self, class: ClassId, name: Name) -> Outcome<Option<(ClassId, u32)>> {
        let mut pending = vec![class];
        // Every class is pushed once per path to it; the ancestry bound of
        // `link` keeps the walk short.
        let mut steps = 0;
        while let Some(id) = pending.pop() {
            steps += 1;
            if steps > MAX_ANCESTORS * 16 {
                break;
            }
            if let Some(slot) = self.class(id).statics.iter().position(|(other, _)| *other == name) {
                return Ok(Some((id, slot as u32)));
            }
            if let Origin::Platform(shape) = self.class(id).origin {
                let text = self.names.text(name);
                if let Some((_, make)) = shape.statics.iter().find(|(other, _)| *other == &*text) {
                    let value = make(self, &[])?;
                    let statics = &mut self.class_mut(id).statics;
                    statics.push((name, value));
                    return Ok(Some((id, statics.len() as u32 - 1)));
                }
            }
            let here = self.class(id);
            pending.extend(here.interfaces.iter().copied());
            pending.extend(here.superclass);
        }
        Ok(None)
    }

    /// The value of a constant of a platform class, null when it has none.
    pub fn named_constant(&mut self, class: &str, name: &str) -> Outcome {
        let class = self.load(LoaderId(0), class)?;
        let name = self.names.intern(name);
        let found = self.find_static(class, name)?;
        Ok(found.and_then(|(owner, slot)| self.class(owner).statics.get(slot as usize).map(|(_, value)| *value)).unwrap_or_default())
    }

    /// The `java.lang.Class` of a class.
    pub fn mirror(&mut self, id: ClassId) -> Outcome<Ref> {
        let mirror = self.class(id).mirror;
        if !mirror.is_null() {
            return Ok(mirror);
        }
        let class = self.load(LoaderId(0), "java/lang/Class")?;
        let mirror = self.allocate(class, Payload::Class(id))?;
        self.class_mut(id).mirror = mirror;
        Ok(mirror)
    }

    /// The class object of a primitive type.
    pub fn primitive_mirror(&mut self, kind: Kind) -> Outcome<Ref> {
        let name = self.names.intern(primitive_name(kind));
        let id = match self.class_index.get(&(LoaderId(0), name)) {
            Some(id) => *id,
            None => self.link(LoaderId(0), primitive_name(kind), None, Vec::new(), Origin::Primitive, Vec::new())?,
        };
        self.mirror(id)
    }
}
