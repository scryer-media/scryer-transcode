//! How a platform call or an instruction ends when it does not just return.

use super::class::Target;
use super::value::{Ref, Value};
use crate::error::{BdjError, CodeFault};
use crate::limits::LimitKind;

/// A platform exception the interpreter itself throws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exc {
    AlreadyBound,
    Arithmetic,
    ArrayIndex,
    ArrayStore,
    ClassCast,
    ClassNotFound,
    CloneNotSupported,
    ClockStarted,
    EmptyStack,
    Error,
    Eof,
    FileNotFound,
    FontNotAvailable,
    IllegalArgument,
    IllegalMonitor,
    IllegalState,
    IllegalThreadState,
    IndexOutOfBounds,
    InitializerError,
    Instantiation,
    InstantiationError,
    Interrupted,
    Io,
    MalformedUrl,
    ManagedCopy,
    NegativeArraySize,
    NoClassDefinition,
    NoSuchAlgorithm,
    NoSuchElement,
    NoSuchMethodError,
    NoPlayer,
    NotBound,
    NullPointer,
    PermissionDenied,
    RasterFormat,
    UnsupportedDrawing,
    InsufficientResources,
    InvalidDiscLocator,
    InvalidLocator,
    InvalidPlayList,
    InvalidServiceComponent,
    MalformedLocator,
    NumberFormat,
    PreparingFailed,
    Security,
    Socket,
    StreamNotAvailable,
    StringIndex,
    UnknownHost,
    UnsupportedOperation,
    UnsupportedEncoding,
}

impl Exc {
    #[cfg(test)]
    pub const ALL: [Exc; 51] = [
        Exc::AlreadyBound,
        Exc::Arithmetic,
        Exc::ArrayIndex,
        Exc::ArrayStore,
        Exc::ClassCast,
        Exc::ClassNotFound,
        Exc::CloneNotSupported,
        Exc::ClockStarted,
        Exc::EmptyStack,
        Exc::Error,
        Exc::Eof,
        Exc::FileNotFound,
        Exc::FontNotAvailable,
        Exc::IllegalArgument,
        Exc::IllegalMonitor,
        Exc::IllegalState,
        Exc::IllegalThreadState,
        Exc::IndexOutOfBounds,
        Exc::InitializerError,
        Exc::Instantiation,
        Exc::InstantiationError,
        Exc::Interrupted,
        Exc::Io,
        Exc::MalformedUrl,
        Exc::ManagedCopy,
        Exc::NegativeArraySize,
        Exc::NoClassDefinition,
        Exc::NoSuchAlgorithm,
        Exc::NoSuchElement,
        Exc::NoSuchMethodError,
        Exc::NoPlayer,
        Exc::NotBound,
        Exc::NullPointer,
        Exc::PermissionDenied,
        Exc::RasterFormat,
        Exc::UnsupportedDrawing,
        Exc::InsufficientResources,
        Exc::InvalidDiscLocator,
        Exc::InvalidLocator,
        Exc::InvalidPlayList,
        Exc::InvalidServiceComponent,
        Exc::MalformedLocator,
        Exc::NumberFormat,
        Exc::PreparingFailed,
        Exc::Security,
        Exc::Socket,
        Exc::StreamNotAvailable,
        Exc::StringIndex,
        Exc::UnknownHost,
        Exc::UnsupportedOperation,
        Exc::UnsupportedEncoding,
    ];

    pub fn class(self) -> &'static str {
        match self {
            Exc::AlreadyBound => "java/rmi/AlreadyBoundException",
            Exc::Arithmetic => "java/lang/ArithmeticException",
            Exc::ArrayIndex => "java/lang/ArrayIndexOutOfBoundsException",
            Exc::ArrayStore => "java/lang/ArrayStoreException",
            Exc::ClassCast => "java/lang/ClassCastException",
            Exc::ClassNotFound => "java/lang/ClassNotFoundException",
            Exc::CloneNotSupported => "java/lang/CloneNotSupportedException",
            Exc::ClockStarted => "javax/media/ClockStartedError",
            Exc::EmptyStack => "java/util/EmptyStackException",
            Exc::Error => "java/lang/Error",
            Exc::Eof => "java/io/EOFException",
            Exc::FileNotFound => "java/io/FileNotFoundException",
            Exc::FontNotAvailable => "org/dvb/ui/FontNotAvailableException",
            Exc::IllegalArgument => "java/lang/IllegalArgumentException",
            Exc::IllegalMonitor => "java/lang/IllegalMonitorStateException",
            Exc::IllegalState => "java/lang/IllegalStateException",
            Exc::IllegalThreadState => "java/lang/IllegalThreadStateException",
            Exc::IndexOutOfBounds => "java/lang/IndexOutOfBoundsException",
            Exc::InitializerError => "java/lang/ExceptionInInitializerError",
            Exc::Instantiation => "java/lang/InstantiationException",
            Exc::InstantiationError => "java/lang/InstantiationError",
            Exc::Interrupted => "java/lang/InterruptedException",
            Exc::Io => "java/io/IOException",
            Exc::MalformedUrl => "java/net/MalformedURLException",
            Exc::ManagedCopy => "com/aacsla/bluray/mc/MCException",
            Exc::NegativeArraySize => "java/lang/NegativeArraySizeException",
            Exc::NoClassDefinition => "java/lang/NoClassDefFoundError",
            Exc::NoSuchAlgorithm => "java/security/NoSuchAlgorithmException",
            Exc::NoSuchElement => "java/util/NoSuchElementException",
            Exc::NoSuchMethodError => "java/lang/NoSuchMethodError",
            Exc::NoPlayer => "javax/media/NoPlayerException",
            Exc::NotBound => "java/rmi/NotBoundException",
            Exc::NullPointer => "java/lang/NullPointerException",
            Exc::PermissionDenied => "org/havi/ui/HPermissionDeniedException",
            Exc::RasterFormat => "org/dvb/ui/DVBRasterFormatException",
            Exc::UnsupportedDrawing => "org/dvb/ui/UnsupportedDrawingOperationException",
            Exc::InvalidPlayList => "org/bluray/media/InvalidPlayListException",
            Exc::InsufficientResources => "javax/tv/service/selection/InsufficientResourcesException",
            Exc::InvalidDiscLocator => "org/davic/net/InvalidLocatorException",
            Exc::InvalidLocator => "javax/tv/locator/InvalidLocatorException",
            Exc::InvalidServiceComponent => "javax/tv/service/selection/InvalidServiceComponentException",
            Exc::MalformedLocator => "javax/tv/locator/MalformedLocatorException",
            Exc::NumberFormat => "java/lang/NumberFormatException",
            Exc::PreparingFailed => "org/bluray/vfs/PreparingFailedException",
            Exc::Security => "java/lang/SecurityException",
            Exc::Socket => "java/net/SocketException",
            Exc::StreamNotAvailable => "org/bluray/media/StreamNotAvailableException",
            Exc::StringIndex => "java/lang/StringIndexOutOfBoundsException",
            Exc::UnknownHost => "java/net/UnknownHostException",
            Exc::UnsupportedOperation => "java/lang/UnsupportedOperationException",
            Exc::UnsupportedEncoding => "java/io/UnsupportedEncodingException",
        }
    }
}

/// What happens with a method's result when its frame ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Then {
    /// The result goes to the caller.
    Push,
    /// The caller gets this value instead.
    Give(Value),
    /// The frame was a static initializer; the caller's instruction runs
    /// again.
    Initialized(super::class::ClassId),
}

/// A method a platform call wants run in its place.
#[derive(Clone, Debug)]
pub(crate) struct Invocation {
    pub target: Target,
    pub arguments: Vec<Value>,
    pub then: Then,
}

#[derive(Clone, Debug)]
pub(crate) enum Flow {
    /// Throw this object.
    Throw(Ref),
    /// Throw a new platform exception.
    Raise(Exc, String),
    /// The instruction is done; the thread gives up the processor in the
    /// state the call set.
    Block,
    /// The thread gives up the processor and runs the instruction again.
    Park,
    /// Frames were pushed that must run first; then the instruction runs
    /// again.
    Retry,
    Invoke(Box<Invocation>),
    Fault(CodeFault),
    Fail(Box<BdjError>),
}

pub(crate) type Outcome<T = Value> = Result<T, Flow>;

impl From<BdjError> for Flow {
    fn from(error: BdjError) -> Self {
        Flow::Fail(Box::new(error))
    }
}

impl From<LimitKind> for Flow {
    fn from(which: LimitKind) -> Self {
        BdjError::Limit { which }.into()
    }
}

impl From<CodeFault> for Flow {
    fn from(fault: CodeFault) -> Self {
        Flow::Fault(fault)
    }
}

pub(crate) fn raise<T>(exception: Exc, message: impl Into<String>) -> Outcome<T> {
    Err(Flow::Raise(exception, message.into()))
}
