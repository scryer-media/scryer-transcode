//! What can end a run on the Rust side.
//!
//! An exception thrown by the disc's own code is not an error here: it is
//! part of the [`crate::RunRecord`].

use crate::limits::LimitKind;
use std::fmt;

/// Why a run could not start or had to stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BdjError {
    /// A file the player needs is not on the disc.
    MissingFile { path: String },
    /// The caller's [`crate::DiscTree`] failed to read a file it listed.
    UnreadableFile { path: String },
    /// A disc structure file does not follow its layout.
    MalformedFile { file: DiscFileKind, path: String, fault: FileFault },
    /// A class file does not follow the class-file layout.
    MalformedClass { class: String, fault: ClassFault },
    /// A method's bytecode is damaged, or it misuses the operand stack.
    MalformedCode { class: String, method: String, instruction: u32, fault: CodeFault },
    /// A method runs an instruction this interpreter does not have.
    UnsupportedInstruction { class: String, method: String, opcode: u8 },
    /// A bound of [`crate::Limits`] was reached.
    Limit { which: LimitKind },
    /// No title of the disc runs a Java application.
    NoJavaTitle,
}

/// Which disc structure a [`BdjError::MalformedFile`] is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiscFileKind {
    Index,
    BdJavaObject,
    PlayList,
    Jar,
}

/// What is wrong with a disc structure file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileFault {
    /// The file ends inside a structure.
    Truncated,
    /// The signature is not the format's.
    Signature,
    /// An offset or length points outside the file.
    OutOfRange,
    /// The file uses a form this reader does not take.
    Unsupported,
    /// Compressed data does not unpack.
    Inflate,
}

/// What is wrong with a class file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClassFault {
    /// The file ends inside a structure.
    Truncated,
    /// The magic number is not a class file's.
    Signature,
    /// The version is outside 45 to 52.
    Version,
    /// A constant pool index names nothing, or a constant of another kind.
    PoolIndex,
    /// A constant pool tag is not known.
    PoolTag,
    /// A name or descriptor is not well formed.
    Descriptor,
    /// The class holds another class's name.
    NameMismatch,
    /// A class is its own ancestor, or its ancestry is too deep.
    Hierarchy,
    /// A method that needs a body has none.
    MissingCode,
}

/// What is wrong with a method's bytecode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CodeFault {
    /// The code ends inside an instruction, or runs past its end.
    Truncated,
    /// A jump or an exception range does not land on an instruction.
    BadTarget,
    /// An opcode the instruction set does not define.
    BadOpcode,
    /// A local variable index outside the method's frame.
    BadLocal,
    /// A constant pool index of the wrong kind.
    BadConstant,
    /// A pop from an empty operand stack.
    StackUnderflow,
    /// A push past the method's stated stack size.
    StackOverflow,
    /// A value of another type than the instruction takes.
    TypeMismatch,
}

impl BdjError {
    /// The stable code of the variant.
    pub fn code(&self) -> &'static str {
        match self {
            BdjError::MissingFile { .. } => codes::MISSING_FILE,
            BdjError::UnreadableFile { .. } => codes::UNREADABLE_FILE,
            BdjError::MalformedFile { .. } => codes::MALFORMED_FILE,
            BdjError::MalformedClass { .. } => codes::MALFORMED_CLASS,
            BdjError::MalformedCode { .. } => codes::MALFORMED_CODE,
            BdjError::UnsupportedInstruction { .. } => codes::UNSUPPORTED_INSTRUCTION,
            BdjError::Limit { .. } => codes::LIMIT,
            BdjError::NoJavaTitle => codes::NO_JAVA_TITLE,
        }
    }
}

/// The codes of [`BdjError::code`].
pub mod codes {
    pub const MISSING_FILE: &str = "BDJ_MISSING_FILE";
    pub const UNREADABLE_FILE: &str = "BDJ_UNREADABLE_FILE";
    pub const MALFORMED_FILE: &str = "BDJ_MALFORMED_FILE";
    pub const MALFORMED_CLASS: &str = "BDJ_MALFORMED_CLASS";
    pub const MALFORMED_CODE: &str = "BDJ_MALFORMED_CODE";
    pub const UNSUPPORTED_INSTRUCTION: &str = "BDJ_UNSUPPORTED_INSTRUCTION";
    pub const LIMIT: &str = "BDJ_LIMIT";
    pub const NO_JAVA_TITLE: &str = "BDJ_NO_JAVA_TITLE";
    /// Every code, for a check that they stay distinct.
    #[cfg(test)]
    pub const ALL: [&str; 8] = [MISSING_FILE, UNREADABLE_FILE, MALFORMED_FILE, MALFORMED_CLASS, MALFORMED_CODE, UNSUPPORTED_INSTRUCTION, LIMIT, NO_JAVA_TITLE];
}

impl fmt::Display for BdjError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BdjError::MissingFile { path } => write!(f, "the disc has no file {path}"),
            BdjError::UnreadableFile { path } => write!(f, "the disc file {path} could not be read"),
            BdjError::MalformedFile { file, path, fault } => write!(f, "{file:?} file {path} is damaged: {fault:?}"),
            BdjError::MalformedClass { class, fault } => write!(f, "class {class} is damaged: {fault:?}"),
            BdjError::MalformedCode { class, method, instruction, fault } => {
                write!(f, "bytecode of {class}.{method} is damaged at instruction {instruction}: {fault:?}")
            }
            BdjError::UnsupportedInstruction { class, method, opcode } => write!(f, "{class}.{method} uses instruction 0x{opcode:02x}, which is not supported"),
            BdjError::Limit { which } => write!(f, "the run reached its limit: {which:?}"),
            BdjError::NoJavaTitle => write!(f, "the disc has no Java title"),
        }
    }
}

impl std::error::Error for BdjError {}

#[cfg(test)]
mod tests {
    use super::codes;
    use std::collections::BTreeSet;

    #[test]
    fn codes_are_distinct_and_carry_the_prefix() {
        assert_eq!(codes::ALL.iter().collect::<BTreeSet<_>>().len(), codes::ALL.len());
        assert!(codes::ALL.iter().all(|code| code.starts_with("BDJ_")));
    }
}
