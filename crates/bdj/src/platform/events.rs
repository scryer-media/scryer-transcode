//! How `java.awt` events reach a component's `process` methods and its
//! listeners, and the chains of listeners disc code builds.

use super::{NativeFn, Natives, nothing};
use crate::draw::ListenerKind;
use crate::limits::LimitKind;
use crate::vm::Vm;
use crate::vm::flow::{Exc, Outcome, Then, raise};
use crate::vm::heap::Payload;
use crate::vm::thread::{QueueKind, Role, Work};
use crate::vm::value::{Arguments, Ref, Value};
use std::collections::BTreeMap;

const MULTICASTER: &str = "java/awt/AWTEventMulticaster";
const PROCESS_EVENT: &str = "(Ljava/awt/AWTEvent;)V";

/// Listeners called for one event, so that a chain made of itself ends.
const MOST_CALLS: usize = 10_000;

/// How deep a chain is taken apart.
const DEEPEST_CHAIN: usize = 1_000;

pub(super) const COMPONENT_MOVED: i32 = 100;
pub(super) const COMPONENT_RESIZED: i32 = 101;
pub(super) const COMPONENT_SHOWN: i32 = 102;
pub(super) const COMPONENT_HIDDEN: i32 = 103;
pub(super) const COMPONENT_ADDED: i32 = 300;
pub(super) const COMPONENT_REMOVED: i32 = 301;
pub(super) const WINDOW_OPENED: i32 = 200;
pub(super) const WINDOW_CLOSED: i32 = 202;
pub(super) const WINDOW_ACTIVATED: i32 = 205;
pub(super) const WINDOW_DEACTIVATED: i32 = 206;
pub(super) const FOCUS_GAINED: i32 = 1004;
pub(super) const FOCUS_LOST: i32 = 1005;

/// The last event number the platform keeps for itself.
const LAST_RESERVED: i32 = 1999;

/// The kinds of event a component processes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventClass {
    Component,
    Container,
    Focus,
    Key,
    Mouse,
    MouseMotion,
    Window,
}

impl EventClass {
    fn of(vm: &Vm, event: Ref) -> Option<EventClass> {
        if vm.is_instance(event, "java/awt/event/KeyEvent") {
            Some(EventClass::Key)
        } else if vm.is_instance(event, "java/awt/event/MouseEvent") {
            Some(if matches!(vm.field_int(event, "id"), 503 | 506) { EventClass::MouseMotion } else { EventClass::Mouse })
        } else if vm.is_instance(event, "java/awt/event/FocusEvent") {
            Some(EventClass::Focus)
        } else if vm.is_instance(event, "java/awt/event/WindowEvent") {
            Some(EventClass::Window)
        } else if vm.is_instance(event, "java/awt/event/ContainerEvent") {
            Some(EventClass::Container)
        } else if vm.is_instance(event, "java/awt/event/ComponentEvent") && matches!(vm.field_int(event, "id"), COMPONENT_MOVED..=COMPONENT_HIDDEN) {
            Some(EventClass::Component)
        } else {
            None
        }
    }

    fn mask(self) -> i64 {
        match self {
            EventClass::Component => 0x1,
            EventClass::Container => 0x2,
            EventClass::Focus => 0x4,
            EventClass::Key => 0x8,
            EventClass::Mouse => 0x10,
            EventClass::MouseMotion => 0x20,
            EventClass::Window => 0x40,
        }
    }

    fn event(self) -> &'static str {
        match self {
            EventClass::Component => "java/awt/event/ComponentEvent",
            EventClass::Container => "java/awt/event/ContainerEvent",
            EventClass::Focus => "java/awt/event/FocusEvent",
            EventClass::Key => "java/awt/event/KeyEvent",
            EventClass::Mouse | EventClass::MouseMotion => "java/awt/event/MouseEvent",
            EventClass::Window => "java/awt/event/WindowEvent",
        }
    }

    /// The component's method for the kind.
    fn method(self) -> (&'static str, &'static str) {
        match self {
            EventClass::Component => ("processComponentEvent", "(Ljava/awt/event/ComponentEvent;)V"),
            EventClass::Container => ("processContainerEvent", "(Ljava/awt/event/ContainerEvent;)V"),
            EventClass::Focus => ("processFocusEvent", "(Ljava/awt/event/FocusEvent;)V"),
            EventClass::Key => ("processKeyEvent", "(Ljava/awt/event/KeyEvent;)V"),
            EventClass::Mouse => ("processMouseEvent", "(Ljava/awt/event/MouseEvent;)V"),
            EventClass::MouseMotion => ("processMouseMotionEvent", "(Ljava/awt/event/MouseEvent;)V"),
            EventClass::Window => ("processWindowEvent", "(Ljava/awt/event/WindowEvent;)V"),
        }
    }

    /// The listener's method for an event, `None` for a number the kind
    /// does not have. It takes what the component's method takes.
    fn heard(self, id: i32) -> Option<&'static str> {
        Some(match (self, id) {
            (EventClass::Component, COMPONENT_MOVED) => "componentMoved",
            (EventClass::Component, COMPONENT_RESIZED) => "componentResized",
            (EventClass::Component, COMPONENT_SHOWN) => "componentShown",
            (EventClass::Component, COMPONENT_HIDDEN) => "componentHidden",
            (EventClass::Container, COMPONENT_ADDED) => "componentAdded",
            (EventClass::Container, COMPONENT_REMOVED) => "componentRemoved",
            (EventClass::Focus, FOCUS_GAINED) => "focusGained",
            (EventClass::Focus, FOCUS_LOST) => "focusLost",
            (EventClass::Key, crate::player::KEY_TYPED) => "keyTyped",
            (EventClass::Key, crate::player::KEY_PRESSED) => "keyPressed",
            (EventClass::Key, crate::player::KEY_RELEASED) => "keyReleased",
            (EventClass::Mouse, 500) => "mouseClicked",
            (EventClass::Mouse, 501) => "mousePressed",
            (EventClass::Mouse, 502) => "mouseReleased",
            (EventClass::Mouse, 504) => "mouseEntered",
            (EventClass::Mouse, 505) => "mouseExited",
            (EventClass::MouseMotion, 503) => "mouseMoved",
            (EventClass::MouseMotion, 506) => "mouseDragged",
            (EventClass::Window, WINDOW_OPENED) => "windowOpened",
            (EventClass::Window, 201) => "windowClosing",
            (EventClass::Window, WINDOW_CLOSED) => "windowClosed",
            (EventClass::Window, 203) => "windowIconified",
            (EventClass::Window, 204) => "windowDeiconified",
            (EventClass::Window, WINDOW_ACTIVATED) => "windowActivated",
            (EventClass::Window, WINDOW_DEACTIVATED) => "windowDeactivated",
            _ => return None,
        })
    }

    fn listeners(self, vm: &Vm, component: Ref) -> Outcome<Vec<Ref>> {
        let component = vm.component(component)?;
        // Both kinds of mouse listener are kept together.
        let hears = |class: &str| component.listening(ListenerKind::Mouse).into_iter().filter(|listener| vm.is_instance(*listener, class)).collect();
        Ok(match self {
            EventClass::Component => component.listening(ListenerKind::Component),
            EventClass::Container => component.listening(ListenerKind::Container),
            EventClass::Focus => component.listening(ListenerKind::Focus),
            EventClass::Key => component.listening(ListenerKind::Key),
            EventClass::Mouse => hears("java/awt/event/MouseListener"),
            EventClass::MouseMotion => hears("java/awt/event/MouseMotionListener"),
            EventClass::Window => component.listening(ListenerKind::Window),
        })
    }
}

/// Who takes an event, and the method of theirs that does.
struct Takers {
    receivers: Vec<Ref>,
    name: &'static str,
    descriptor: &'static str,
}

impl Vm {
    /// The disc's own method that takes a component's events of a kind.
    fn processor(&mut self, component: Ref, class: EventClass) -> Outcome<Option<(&'static str, &'static str)>> {
        if self.disc_method(component, "processEvent", PROCESS_EVENT)?.is_some() {
            return Ok(Some(("processEvent", PROCESS_EVENT)));
        }
        let (name, descriptor) = class.method();
        Ok(self.disc_method(component, name, descriptor)?.map(|_| (name, descriptor)))
    }

    /// Whether a component does anything with a key.
    pub fn takes_keys(&mut self, component: Ref) -> bool {
        let Ok(found) = self.component(component) else { return false };
        if !found.listening(ListenerKind::Key).is_empty() {
            return true;
        }
        found.wanted_events & EventClass::Key.mask() != 0 && matches!(self.processor(component, EventClass::Key), Ok(Some(_)))
    }

    /// Whether a component asked for a kind of event, by a listener or
    /// without one.
    fn wants(&self, component: Ref, class: EventClass) -> Outcome<bool> {
        Ok(self.component(component)?.wanted_events & class.mask() != 0 || !class.listeners(self, component)?.is_empty())
    }

    /// Tells a component what happened to it, when it asked to know.
    pub fn tell(&mut self, component: Ref, class: EventClass, id: i32) -> Outcome<()> {
        if !self.wants(component, class)? {
            return Ok(());
        }
        let event = self.make(class.event(), &[("source", Value::Ref(component)), ("id", Value::Int(id))])?;
        self.hand_out(component, event, 0)
    }

    /// Tells a container what was put into it or taken out. Its listeners
    /// are called before the change returns, as in Java, and not in turn
    /// with the other events.
    pub fn tell_container(&mut self, holder: Ref, id: i32, child: Ref) -> Outcome<()> {
        let class = EventClass::Container;
        if !self.wants(holder, class)? {
            return Ok(());
        }
        let event = self.make(class.event(), &[("source", Value::Ref(holder)), ("id", Value::Int(id)), ("child", Value::Ref(child))])?;
        if let Some(takers) = self.takers(holder, class, id)? {
            for taker in takers.receivers {
                self.call(taker, takers.name, takers.descriptor, &[Value::Ref(event)])?;
            }
        }
        Ok(())
    }

    /// Who takes an event of a component. The disc's own `process` method
    /// does when there is one, and calls the listeners only by calling the
    /// method it replaces; otherwise the listeners do.
    fn takers(&mut self, component: Ref, class: EventClass, id: i32) -> Outcome<Option<Takers>> {
        let listeners = class.listeners(self, component)?;
        Ok(match self.processor(component, class)? {
            Some((name, descriptor)) => Some(Takers { receivers: vec![component], name, descriptor }),
            None => class.heard(id).map(|name| Takers { receivers: listeners, name, descriptor: class.method().1 }),
        })
    }

    /// Queues an event for those who take it.
    pub fn hand_out(&mut self, component: Ref, event: Ref, delay: u64) -> Outcome<()> {
        let id = self.field_int(event, "id");
        let Some(class) = EventClass::of(self, event) else {
            if id > LAST_RESERVED && self.disc_method(component, "processEvent", PROCESS_EVENT)?.is_some() {
                self.notify_listener(component, QueueKind::Awt, delay, "processEvent", PROCESS_EVENT, event)?;
            }
            return Ok(());
        };
        if !self.wants(component, class)? {
            return Ok(());
        }
        if let Some(takers) = self.takers(component, class, id)? {
            for taker in takers.receivers {
                self.notify_listener(taker, QueueKind::Awt, delay, takers.name, takers.descriptor, event)?;
            }
        }
        Ok(())
    }
}

/// `processEvent`: picks the method for the event's kind.
fn process(vm: &mut Vm, a: &[Value]) -> Outcome {
    if a.at(1).is_null() {
        return raise(Exc::NullPointer, "");
    }
    let Some(class) = EventClass::of(vm, a.at(1)) else { return Ok(Value::Nothing) };
    let (name, descriptor) = class.method();
    Err(vm.tail_call(a.this(), name, descriptor, &[a.value(1)], Then::Push))
}

/// The `process` method of one kind: calls the listeners.
fn process_one(vm: &mut Vm, a: &[Value], class: EventClass) -> Outcome {
    if a.at(1).is_null() {
        return raise(Exc::NullPointer, "");
    }
    let Some(name) = class.heard(vm.field_int(a.at(1), "id")) else { return Ok(Value::Nothing) };
    let listeners = class.listeners(vm, a.this())?;
    vm.call_each(&listeners, name, class.method().1, a.value(1))
}

fn enable(vm: &mut Vm, a: &[Value], change: fn(i64, i64) -> i64) -> Outcome {
    let component = vm.component_mut(a.this())?;
    component.wanted_events = change(component.wanted_events, a.long(1));
    Ok(Value::Nothing)
}

const PROCESSING: &[(&str, &str, NativeFn)] = &[
    ("processEvent", "", process),
    ("processComponentEvent", "", |vm, a| process_one(vm, a, EventClass::Component)),
    ("processContainerEvent", "", |vm, a| process_one(vm, a, EventClass::Container)),
    ("processFocusEvent", "", |vm, a| process_one(vm, a, EventClass::Focus)),
    ("processKeyEvent", "", |vm, a| process_one(vm, a, EventClass::Key)),
    ("processMouseEvent", "", |vm, a| process_one(vm, a, EventClass::Mouse)),
    ("processMouseMotionEvent", "", |vm, a| process_one(vm, a, EventClass::MouseMotion)),
    ("processWindowEvent", "", |vm, a| process_one(vm, a, EventClass::Window)),
    ("enableEvents", "", |vm, a| enable(vm, a, |wanted, mask| wanted | mask)),
    ("disableEvents", "", |vm, a| enable(vm, a, |wanted, mask| wanted & !mask)),
];

// ----- chains of listeners -----

fn chained(vm: &mut Vm, first: Ref, second: Ref) -> Outcome<Ref> {
    match (first.is_null(), second.is_null()) {
        (true, _) => Ok(second),
        (_, true) => Ok(first),
        (false, false) => vm.make(MULTICASTER, &[("a", Value::Ref(first)), ("b", Value::Ref(second))]),
    }
}

/// A chain without a listener. A chain that does not hold it is handed back
/// as it is.
fn without(vm: &mut Vm, chain: Ref, listener: Ref) -> Outcome<Ref> {
    without_in(vm, chain, listener, 0, &mut BTreeMap::new())
}

/// `done` has what became of each chain already seen: disc code can build one
/// that reaches the same chain in very many ways.
fn without_in(vm: &mut Vm, chain: Ref, listener: Ref, depth: usize, done: &mut BTreeMap<Ref, Ref>) -> Outcome<Ref> {
    if chain == listener || chain.is_null() {
        return Ok(Ref::NULL);
    }
    if !vm.is_instance(chain, MULTICASTER) {
        return Ok(chain);
    }
    if depth >= DEEPEST_CHAIN {
        return Err(LimitKind::CallDepth.into());
    }
    if let Some(left) = done.get(&chain) {
        return Ok(*left);
    }
    vm.work(4)?;
    let (first, second) = (vm.field_ref(chain, "a"), vm.field_ref(chain, "b"));
    if listener == first {
        return Ok(second);
    }
    if listener == second {
        return Ok(first);
    }
    let left = without_in(vm, first, listener, depth + 1, done)?;
    let right = without_in(vm, second, listener, depth + 1, done)?;
    let rest = if left == first && right == second { chain } else { chained(vm, left, right)? };
    done.insert(chain, rest);
    Ok(rest)
}

/// The listeners of a chain in the order they are called.
fn links(vm: &mut Vm, chain: Ref) -> Vec<Ref> {
    let mut found = Vec::new();
    let mut waiting = vec![vm.field_ref(chain, "b"), vm.field_ref(chain, "a")];
    let mut budget = MOST_CALLS;
    while let Some(r) = waiting.pop() {
        budget -= 1;
        if budget == 0 {
            break;
        }
        if r.is_null() {
            continue;
        }
        if vm.is_exactly(r, MULTICASTER) {
            waiting.extend([vm.field_ref(r, "b"), vm.field_ref(r, "a")]);
        } else {
            found.push(r);
        }
    }
    vm.charge(found.len());
    found
}

macro_rules! chain {
    ($($event:literal: $($name:literal)*;)*) => {
        &[
            ("<init>", "", |vm: &mut Vm, a: &[Value]| {
                vm.set_field(a.this(), "a", a.value(1));
                vm.set_field(a.this(), "b", a.value(2));
                Ok(Value::Nothing)
            }),
            ("add", "", |vm: &mut Vm, a: &[Value]| chained(vm, a.at(0), a.at(1)).map(Value::Ref)),
            ("addInternal", "", |vm: &mut Vm, a: &[Value]| chained(vm, a.at(0), a.at(1)).map(Value::Ref)),
            ("remove", "(Ljava/util/EventListener;)", |vm: &mut Vm, a: &[Value]| {
                // A chain is not a listener of its own.
                if a.at(1) == a.this() { Ok(a.value(0)) } else { without(vm, a.this(), a.at(1)).map(Value::Ref) }
            }),
            ("remove", "", |vm: &mut Vm, a: &[Value]| without(vm, a.at(0), a.at(1)).map(Value::Ref)),
            ("removeInternal", "", |vm: &mut Vm, a: &[Value]| without(vm, a.at(0), a.at(1)).map(Value::Ref)),
            $($(($name, "", |vm: &mut Vm, a: &[Value]| {
                let links = links(vm, a.this());
                vm.call_each(&links, $name, concat!("(Ljava/awt/event/", $event, ";)V"), a.value(1))
            }),)*)*
        ]
    };
}

const CHAIN: &[(&str, &str, NativeFn)] = chain! {
    "ActionEvent": "actionPerformed";
    "ComponentEvent": "componentHidden" "componentMoved" "componentResized" "componentShown";
    "ContainerEvent": "componentAdded" "componentRemoved";
    "FocusEvent": "focusGained" "focusLost";
    "KeyEvent": "keyPressed" "keyReleased" "keyTyped";
    "MouseEvent": "mouseClicked" "mouseDragged" "mouseEntered" "mouseExited" "mouseMoved" "mousePressed" "mouseReleased";
    "WindowEvent": "windowActivated" "windowClosed" "windowClosing" "windowDeactivated" "windowDeiconified" "windowIconified" "windowOpened";
};

// ----- the event queue -----

/// Hands an event disc code made to its component.
pub(super) fn dispatch(vm: &mut Vm, event: Ref) -> Outcome {
    if event.is_null() {
        return raise(Exc::NullPointer, "");
    }
    let source = vm.field_ref(event, "source");
    if matches!(vm.payload(source), Ok(Payload::Component(_))) {
        vm.hand_out(source, event, 0)?;
    }
    Ok(Value::Nothing)
}

fn is_event_thread(vm: &Vm) -> bool {
    vm.current.role == Role::Queue(QueueKind::Awt)
}

const EVENT_QUEUE: &[(&str, &str, NativeFn)] = &[
    ("<init>", "", nothing),
    ("postEvent", "", |vm, a| dispatch(vm, a.at(1))),
    ("isDispatchThread", "", |vm, _| Ok(Value::of(is_event_thread(vm)))),
    ("invokeLater", "", |vm, a| {
        let app = vm.current.app;
        vm.post(app, QueueKind::Awt, 0, Work::Call { receiver: a.at(0), name: "run", descriptor: "()V", arguments: Vec::new() })?;
        Ok(Value::Nothing)
    }),
    ("invokeAndWait", "", |vm, a| {
        if is_event_thread(vm) {
            // The thread would wait for itself.
            return raise(Exc::Error, "Cannot call invokeAndWait from the event dispatcher thread");
        }
        if a.at(0).is_null() {
            return raise(Exc::NullPointer, "");
        }
        vm.hand_over(QueueKind::Awt, a.at(0))
    }),
];

pub(super) const NATIVES: Natives = &[("java/awt/Component", PROCESSING), (MULTICASTER, CHAIN), ("java/awt/EventQueue", EVENT_QUEUE)];
