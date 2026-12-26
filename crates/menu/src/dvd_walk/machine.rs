//! The registers of a DVD player, and what one command does to them.
//!
//! Every value is held with the places it comes from ([`Places`]): which
//! registers, as they were when the player last stopped, it was worked out of
//! or was chosen by. A command that decides where to go adds what it compared
//! to the places that were read. So the commands themselves show which
//! registers a way hangs on, and that the others never matter to it.

use super::Doubt;
use super::nav::Command;

/// What a register holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Value {
    Known(u16),
    /// Nothing on the disc says, and why.
    Unknown(Doubt),
}

/// The system registers the walk itself sets.
pub(super) const LANGUAGE: usize = 0;
pub(super) const AUDIO: usize = 1;
pub(super) const SUBTITLE: usize = 2;
const ANGLE: usize = 3;
pub(super) const TITLE: usize = 4;
pub(super) const SET_TITLE: usize = 5;
pub(super) const CHAIN: usize = 6;
pub(super) const PART: usize = 7;
pub(super) const BUTTON: usize = 8;
const TIMER: usize = 9;
const TIMER_CHAIN: usize = 10;
const COUNTRY: usize = 12;
const PARENTAL: usize = 13;
const SUBTITLE_LANGUAGE: usize = 18;
const AUDIO_LANGUAGE: usize = 16;
const REGION: usize = 20;

const GENERAL: usize = 16;
const SYSTEM: usize = 24;
/// The registers from [`TITLE`] to [`BUTTON`], kept with a title that is left.
const KEPT: usize = 5;
/// Where those are among what is held.
const LEFT_WITH: usize = GENERAL + SYSTEM;
const HELD: usize = LEFT_WITH + KEPT;
/// The place of the title that was left, and of which registers count.
const LEFT: usize = HELD;
const COUNTING: usize = HELD + 1;
/// How many places a player keeps something in.
pub(super) const PLACES: usize = HELD + 2;

/// A set of places, a bit each: the general registers, the system registers,
/// those kept with the title that was left, that title, and which registers
/// count seconds.
pub(super) type Places = u64;
const _: () = assert!(PLACES <= 64);

/// A value and the places it comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Held {
    value: Value,
    from: Places,
}

impl Held {
    const fn known(value: u16) -> Self {
        Self { value: Value::Known(value), from: 0 }
    }

    const fn unknown(why: Doubt) -> Self {
        Self { value: Value::Unknown(why), from: 0 }
    }
}

/// The title that was left for a menu, and where it goes on when the menu
/// resumes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Left {
    Nothing,
    Title {
        set: u8,
        chain: u16,
        cell: u8,
    },
    /// There may be one, and which is not known.
    Unknown,
}

/// All that a player remembers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct State {
    /// The general registers, the system registers and the kept ones.
    held: [Held; HELD],
    left: Left,
    left_from: Places,
    /// The general registers that count seconds.
    counting: u16,
    counting_from: Places,
}

/// What a state holds in some places, and nothing of the others.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Kept {
    held: Vec<Value>,
    left: Option<Left>,
    counting: Option<u16>,
}

/// Where a command goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Link {
    TopCell,
    NextCell,
    PreviousCell,
    TopProgram,
    NextProgram,
    PreviousProgram,
    TopChain,
    NextChain,
    PreviousChain,
    Up,
    Tail,
    Resume,
    Chain(u16),
    Part(u16),
    Program(u8),
    Cell(u8),
    Exit,
    Title(u8),
    SetTitle(u8),
    SetPart(u8, u16),
    /// To the menus, from a title with where to go on in it: `0` for the
    /// cell that is playing.
    Menus(Menus, Option<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Menus {
    FirstPlay,
    Manager(u8),
    /// A menu of a set, 0 for the one that plays, and the title of it that is
    /// then the current one.
    Set {
        set: u8,
        title: u8,
        menu: u8,
    },
    ManagerChain(u16),
}

/// What a command comes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Next,
    /// To the command of this number in its list, from 1.
    Line(u8),
    Break,
    Go(Link),
}

/// One of the two values a command compares.
#[derive(Clone, Copy)]
enum Side {
    Given(u16),
    /// A register of either kind, as a command names one.
    Register(u8),
}

impl State {
    /// A player that was just started: its menus in `language`, and its audio
    /// stream not chosen.
    pub(super) fn new(language: [u8; 2]) -> Self {
        let mut state = Self { held: [Held::known(0); HELD], left: Left::Nothing, left_from: 0, counting: 0, counting_from: 0 };
        let language = u16::from_be_bytes(language.map(|letter| letter.to_ascii_lowercase()));
        for (at, value) in [
            (LANGUAGE, language),
            (AUDIO, 15),
            (SUBTITLE, 62),
            (ANGLE, 1),
            (TITLE, 1),
            (SET_TITLE, 1),
            (PART, 1),
            (BUTTON, 1 << 10),
            (COUNTRY, u16::from_be_bytes(*b"US")),
            (PARENTAL, 15),
            (AUDIO_LANGUAGE, language),
            (SUBTITLE_LANGUAGE, language),
            (REGION, 1),
        ] {
            state.set_system(at, Value::Known(value));
        }
        state
    }

    /// A player with its menus in `language` of which nothing else is known,
    /// but that no register other than those of `counting` counts seconds.
    /// What no command can set is as it is in every player.
    pub(super) fn unknown(language: [u8; 2], counting: u16) -> Self {
        let mut state = Self { left: Left::Unknown, counting, ..Self::new(language) };
        let open = Held::unknown(Doubt::Limit);
        for (at, held) in state.held.iter_mut().enumerate() {
            let set_by_commands = !(GENERAL..LEFT_WITH).contains(&at) || (GENERAL + AUDIO..=GENERAL + TIMER_CHAIN).contains(&at);
            if set_by_commands {
                let counts = at < GENERAL && counting >> at & 1 == 1 || at == GENERAL + TIMER;
                *held = if counts { Held::unknown(Doubt::Timer) } else { open };
            }
        }
        state
    }

    /// From here on, what is held comes from where it is now.
    pub(super) fn begin(&mut self) {
        self.held.iter_mut().enumerate().for_each(|(at, held)| held.from = 1 << at);
        self.left_from = 1 << LEFT;
        self.counting_from = 1 << COUNTING;
    }

    /// Where what each place holds comes from.
    pub(super) fn sources(&self) -> [Places; PLACES] {
        std::array::from_fn(|at| match at {
            LEFT => self.left_from,
            COUNTING => self.counting_from,
            _ => self.held.get(at).map_or(0, |held| held.from),
        })
    }

    /// What is held in `places`.
    pub(super) fn kept(&self, places: Places) -> Kept {
        let wanted = |at: usize| places >> at & 1 == 1;
        Kept {
            held: self.held.iter().enumerate().filter(|(at, _)| wanted(*at)).map(|(_, held)| held.value).collect(),
            left: wanted(LEFT).then_some(self.left),
            counting: wanted(COUNTING).then_some(self.counting),
        }
    }

    /// The system register `register`, which decides where to go.
    pub(super) fn system(&self, register: usize, reads: &mut Places) -> Value {
        let held = self.register(0x80 | (register & 0x1f) as u8);
        *reads |= held.from;
        held.value
    }

    /// Set the system register `register` to what does not hang on anything.
    pub(super) fn set_system(&mut self, register: usize, value: Value) {
        self.keep_system(register, Held { value, from: 0 });
    }

    fn keep_system(&mut self, register: usize, new: Held) {
        if register < SYSTEM
            && let Some(held) = self.held.get_mut(GENERAL + register)
        {
            *held = new;
        }
    }

    /// Choose the button `number`, as a link or a person does.
    pub(super) fn choose(&mut self, number: u8) {
        self.set_system(BUTTON, Value::Known(u16::from(number & 0x3f) << 10));
    }

    /// Remember the title that is playing.
    pub(super) fn leave(&mut self, set: u8, chain: u16, cell: u8) {
        (self.left, self.left_from) = (Left::Title { set, chain, cell }, 0);
        self.held.copy_within(GENERAL + TITLE..=GENERAL + BUTTON, LEFT_WITH);
    }

    /// Go back to the title that was left, and say which.
    pub(super) fn resume(&mut self, reads: &mut Places) -> Left {
        *reads |= self.left_from;
        if let Left::Title { .. } = self.left {
            self.held.copy_within(LEFT_WITH..HELD, GENERAL + TITLE);
        }
        self.left
    }

    fn general(&self, register: u8) -> Held {
        self.held[usize::from(register & 0xf)]
    }

    fn counts(&self, register: u8) -> bool {
        self.counting >> (register & 0xf) & 1 == 1
    }

    fn set_general(&mut self, register: u8, new: Held) {
        let from = new.from | self.counting_from;
        let value = if self.counts(register) { Value::Unknown(Doubt::Timer) } else { new.value };
        self.held[usize::from(register & 0xf)] = Held { value, from };
    }

    /// Of either kind, as a command names one.
    fn register(&self, name: u8) -> Held {
        let at = usize::from(name & 0x1f);
        if name & 0x80 == 0 {
            self.general(name)
        } else if at < SYSTEM {
            self.held[GENERAL + at]
        } else {
            Held::known(0)
        }
    }

    fn side(&self, side: Side) -> Held {
        match side {
            Side::Given(value) => Held::known(value),
            Side::Register(name) => self.register(name),
        }
    }

    /// Whether the comparison of a command holds, `left` with `right`; and
    /// the places that hangs on.
    fn holds(&self, command: &Command, left: Side, right: Side) -> (Result<bool, Doubt>, Places) {
        let compare: fn(&u16, &u16) -> bool = match comparison(command) {
            0 => return (Ok(true), 0),
            1 => |a, b| a & b != 0,
            EQUAL => u16::eq,
            UNEQUAL => u16::ne,
            4 => u16::ge,
            5 => u16::gt,
            6 => u16::le,
            _ => u16::lt,
        };
        let (left, right) = (self.side(left), self.side(right));
        let holds = match (left.value, right.value) {
            (Value::Known(left), Value::Known(right)) => Ok(compare(&left, &right)),
            (Value::Unknown(why), _) | (_, Value::Unknown(why)) => Err(why),
        };
        (holds, left.from | right.from)
    }

    /// Whether a comparison that decides where to go holds. Where nothing
    /// says, it is as `decided`, and a register that must then be equal to a
    /// known value holds that from here on.
    fn decides(&mut self, command: &Command, left: Side, right: Side, decided: Option<bool>, reads: &mut Places) -> Result<bool, Doubt> {
        let (holds, on) = self.holds(command, left, right);
        *reads |= on;
        let why = match holds {
            Ok(holds) => return Ok(holds),
            Err(why) => why,
        };
        let way = decided.ok_or(why)?;
        let equal = matches!((comparison(command), way), (EQUAL, true) | (UNEQUAL, false));
        for (one, other) in [(left, right), (right, left)] {
            // One that counts is another the next moment.
            if let (true, Side::Register(name), Value::Known(value)) = (equal, one, self.side(other).value)
                && !matches!(self.register(name).value, Value::Known(_) | Value::Unknown(Doubt::Timer))
            {
                let held = Held { value: Value::Known(value), from: on };
                match name & 0x80 {
                    0 => self.set_general(name, held),
                    _ => self.keep_system((name & 0x1f).into(), held),
                }
            }
        }
        Ok(way)
    }

    /// Do `set` when a comparison holds that decides nothing else: what it
    /// may have set comes from what was compared, whether it did or not, and
    /// is unknown when that is.
    fn set_when(&mut self, (holds, on): (Result<bool, Doubt>, Places), set: impl FnOnce(&mut Self)) {
        if (holds, on) == (Ok(true), 0) {
            return set(self);
        }
        let before = self.clone();
        set(self);
        for (now, was) in self.held.iter_mut().zip(&before.held) {
            if now != was {
                now.from |= was.from | on;
                match holds {
                    Ok(true) => {}
                    Ok(false) => now.value = was.value,
                    Err(why) if now.value != was.value => now.value = Value::Unknown(why),
                    Err(_) => {}
                }
            }
        }
        if self.counting != before.counting {
            self.counting_from |= on;
            match holds {
                Ok(true) => {}
                Ok(false) => self.counting = before.counting,
                // It may count.
                Err(_) => self.counting |= before.counting,
            }
        }
    }

    /// Run `command`, and add the places that decided where it goes to
    /// `reads`. An error is a choice that hangs on a value nothing on the
    /// disc says: the state is then as it was, and the command can be run
    /// both ways, each `decided`.
    pub(super) fn run(&mut self, command: &Command, decided: Option<bool>, reads: &mut Places) -> Result<Step, Doubt> {
        let given = command[1] & 0x80 != 0;
        let operand = |at: usize| operand(command, given, at);
        // The places a command has what it compares.
        let early = (Side::Register(command[3]), operand(4));
        let late = (Side::Register(command[6]), Side::Register(command[7]));
        let of_set = (Side::Register(command[2]), operand(6));
        let own = (Side::Register(command[1] & 0xf), operand(4));
        let mut decides = |state: &mut Self, (left, right)| state.decides(command, left, right, decided, reads);
        let links = command[1] & 0xf != 0;
        match command[0] >> 5 {
            0 => {
                let step = match command[1] & 0xf {
                    1 | 3 => Step::Line(command[7]),
                    2 => Step::Break,
                    _ => return Ok(Step::Next),
                };
                Ok(if decides(self, early)? { step } else { Step::Next })
            }
            1 if command[0] & 0x10 != 0 => Ok(if decides(self, late)? { jump(command) } else { Step::Next }),
            1 => Ok(if decides(self, early)? { self.link(command) } else { Step::Next }),
            2 if links => {
                if !decides(self, late)? {
                    return Ok(Step::Next);
                }
                self.set_player(command);
                Ok(self.link(command))
            }
            2 => {
                self.set_when(self.holds(command, late.0, late.1), |state| state.set_player(command));
                Ok(Step::Next)
            }
            3 => {
                let set = |state: &mut Self| {
                    let source = state.side(self::operand(command, command[0] & 0x10 != 0, 4));
                    state.calculate(command[0] & 0xf, command[3], source, command[5]);
                };
                if !links {
                    self.set_when(self.holds(command, of_set.0, of_set.1), set);
                    return Ok(Step::Next);
                }
                if !decides(self, of_set)? {
                    return Ok(Step::Next);
                }
                set(self);
                Ok(self.link(command))
            }
            kind @ 4..=6 => {
                let set = |state: &mut Self| {
                    let source = state.side(self::operand(command, command[0] & 0x10 != 0, 2));
                    state.calculate(command[0] & 0xf, command[1], source, command[3]);
                };
                match kind {
                    // It sets, then goes when the comparison holds.
                    4 if goes_near(command) => {
                        let before = self.clone();
                        set(self);
                        match decides(self, own) {
                            Ok(true) => Ok(self.near(command)),
                            Ok(false) => Ok(Step::Next),
                            Err(why) => {
                                *self = before;
                                Err(why)
                            }
                        }
                    }
                    4 => {
                        set(self);
                        Ok(Step::Next)
                    }
                    // It does both when that holds.
                    5 if goes_near(command) => {
                        if !decides(self, own)? {
                            return Ok(Step::Next);
                        }
                        set(self);
                        Ok(self.near(command))
                    }
                    // It sets when that holds, and goes anyway.
                    _ => {
                        self.set_when(self.holds(command, own.0, own.1), set);
                        Ok(self.near(command))
                    }
                }
            }
            _ => Ok(Step::Next),
        }
    }

    /// Set what a player keeps for itself.
    fn set_player(&mut self, command: &Command) {
        let given = command[0] & 0x10 != 0;
        match command[0] & 0xf {
            1 => {
                for (register, byte) in [(AUDIO, command[3]), (SUBTITLE, command[4]), (ANGLE, command[5])] {
                    if byte & 0x80 != 0 {
                        let value = if given { Held::known(u16::from(byte & 0x7f)) } else { self.general(byte) };
                        self.keep_system(register, value);
                    }
                }
            }
            2 => {
                self.set_system(TIMER, Value::Unknown(Doubt::Timer));
                self.set_system(TIMER_CHAIN, Value::Known(u16::from_be_bytes([command[4], command[5]])));
            }
            3 => {
                let (value, bit) = (self.side(operand(command, given, 2)), 1 << (command[5] & 0xf));
                self.counting = if command[5] & 0x80 != 0 { self.counting | bit } else { self.counting & !bit };
                self.set_general(command[5], value);
            }
            6 => {
                let value = self.side(operand(command, given, 4));
                self.keep_system(BUTTON, value);
            }
            _ => {}
        }
    }

    /// `register` with `source` by the operation `operation`; `other` is the
    /// register `source` is of, which an exchange sets too.
    fn calculate(&mut self, operation: u8, register: u8, source: Held, other: u8) {
        let held = self.general(register);
        let both = |calculate: fn(u16, u16) -> u16| Held {
            value: match (held.value, source.value) {
                (Value::Known(held), Value::Known(source)) => Value::Known(calculate(held, source)),
                (Value::Unknown(why), _) | (_, Value::Unknown(why)) => Value::Unknown(why),
            },
            from: held.from | source.from,
        };
        let new = match operation {
            1 => source,
            2 => {
                if other & 0x80 == 0 {
                    self.set_general(other, held);
                }
                source
            }
            3 => both(u16::saturating_add),
            4 => both(u16::saturating_sub),
            5 => both(u16::saturating_mul),
            6 => both(|a, b| a.checked_div(b).unwrap_or(u16::MAX)),
            7 => both(|a, b| a.checked_rem(b).unwrap_or(u16::MAX)),
            8 => Held::unknown(Doubt::Random),
            9 => both(|a, b| a & b),
            10 => both(|a, b| a | b),
            11 => both(|a, b| a ^ b),
            _ => return,
        };
        self.set_general(register, new);
    }

    fn link(&mut self, command: &Command) -> Step {
        let number = u16::from_be_bytes([command[6], command[7]]);
        let link = match command[1] & 0xf {
            1 => return self.near(command),
            4 => return Step::Go(Link::Chain(number & 0x7fff)),
            5 => Link::Part(number & 0x3ff),
            6 => Link::Program(command[7] & 0x7f),
            7 => Link::Cell(command[7]),
            _ => return Step::Next,
        };
        self.chosen_by(command);
        Step::Go(link)
    }

    /// A link to somewhere near where the player is.
    fn near(&mut self, command: &Command) -> Step {
        self.chosen_by(command);
        nearby(command).map_or(Step::Next, Step::Go)
    }

    /// The button a link chooses on the way, when it names one.
    fn chosen_by(&mut self, command: &Command) {
        if command[6] >> 2 != 0 {
            self.choose(command[6] >> 2);
        }
    }
}

const EQUAL: u8 = 2;
const UNEQUAL: u8 = 3;

/// Which comparison a command makes; 0 for none.
fn comparison(command: &Command) -> u8 {
    (command[1] >> 4) & 7
}

/// The two bytes at `at`, or the register the second names.
fn operand(command: &Command, given: bool, at: usize) -> Side {
    let [first, second] = [command[at], command[at + 1]];
    if given { Side::Given(u16::from_be_bytes([first, second])) } else { Side::Register(second) }
}

/// Where near the player the end of a command says to go, if it does.
fn nearby(command: &Command) -> Option<Link> {
    Some(match command[7] & 0x1f {
        0x01 => Link::TopCell,
        0x02 => Link::NextCell,
        0x03 => Link::PreviousCell,
        0x05 => Link::TopProgram,
        0x06 => Link::NextProgram,
        0x07 => Link::PreviousProgram,
        0x09 => Link::TopChain,
        0x0a => Link::NextChain,
        0x0b => Link::PreviousChain,
        0x0c => Link::Up,
        0x0d => Link::Tail,
        0x10 => Link::Resume,
        _ => return None,
    })
}

/// Whether that says anything: where to go, or which button to choose.
fn goes_near(command: &Command) -> bool {
    nearby(command).is_some() || command[6] >> 2 != 0
}

/// The general register a command has count seconds, as a bit; 0 for none.
pub(super) fn counter(command: &Command) -> u16 {
    if command[0] >> 5 == 2 && command[0] & 0xf == 3 && command[5] & 0x80 != 0 { 1 << (command[5] & 0xf) } else { 0 }
}

fn jump(command: &Command) -> Step {
    let [.., third, title, call, to, _, _] = *command;
    let number = u16::from_be_bytes([third, title]);
    let menu = to & 0xf;
    Step::Go(match command[1] & 0xf {
        1 => Link::Exit,
        2 => Link::Title(to & 0x7f),
        3 => Link::SetTitle(to & 0x7f),
        5 => Link::SetPart(to & 0x7f, number & 0x3ff),
        6 => Link::Menus(
            match to >> 6 {
                0 => Menus::FirstPlay,
                1 => Menus::Manager(menu),
                2 => Menus::Set { set: call, title, menu },
                _ => Menus::ManagerChain(number & 0x7fff),
            },
            None,
        ),
        8 => Link::Menus(
            match to >> 6 {
                0 => Menus::FirstPlay,
                1 => Menus::Manager(menu),
                2 => Menus::Set { set: 0, title: 0, menu },
                _ => Menus::ManagerChain(number & 0x7fff),
            },
            Some(call),
        ),
        _ => return Step::Next,
    })
}
