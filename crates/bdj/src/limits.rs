//! The bounds of a run.
//!
//! Every default is far above what a real menu needs. A bound is a ceiling:
//! nothing is allocated because a limit allows it.

/// The bounds of one run. Reaching one ends the run with
/// [`crate::BdjError::Limit`], if it does not say otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Bytecode instructions, with the work of large platform calls counted in.
    pub instructions: u64,
    /// Virtual time from the start of the run, in nanoseconds.
    pub virtual_time_ns: u64,
    /// Estimated bytes held by the Java heap after a collection.
    pub heap_bytes: u64,
    /// Objects held by the Java heap.
    pub heap_objects: u64,
    /// Java threads alive at one time.
    pub threads: usize,
    /// Method calls nested in one thread.
    pub call_depth: usize,
    /// Classes linked, the platform's included.
    pub classes: usize,
    /// Entries in one JAR.
    pub jar_entries: usize,
    /// Uncompressed bytes of one JAR entry.
    pub jar_entry_bytes: u64,
    /// Bytes of one disc file.
    pub file_bytes: u64,
    /// Bytes read from the disc over the run, each file counted once per
    /// read and each JAR entry when it is unpacked.
    pub disc_bytes: u64,
    /// Elements of one Java array or collection.
    pub array_elements: usize,
    /// UTF-16 units of one string.
    pub string_units: usize,
    /// Bytes written to the virtual storage areas.
    pub storage_bytes: u64,
    /// Events in the record.
    pub events: usize,
    /// Items kept for one drawing surface.
    pub surface_items: usize,
    /// UTF-16 units kept of one drawn text. Reaching this or `surface_items`
    /// does not end the run: the text is cut, and an item too many counted.
    pub drawn_text_units: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            instructions: 50_000_000_000,
            virtual_time_ns: 48 * 3600 * 1_000_000_000,
            heap_bytes: 2 << 30,
            heap_objects: 20_000_000,
            threads: 4096,
            call_depth: 8192,
            classes: 50_000,
            jar_entries: 65_535,
            jar_entry_bytes: 256 << 20,
            file_bytes: 512 << 20,
            disc_bytes: 16 << 30,
            array_elements: 64 << 20,
            string_units: 16 << 20,
            storage_bytes: 256 << 20,
            events: 1_000_000,
            surface_items: 20_000,
            drawn_text_units: 4096,
        }
    }
}

/// Which bound a run reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LimitKind {
    Instructions,
    VirtualTime,
    HeapBytes,
    HeapObjects,
    Threads,
    CallDepth,
    Classes,
    JarEntries,
    JarEntryBytes,
    FileBytes,
    DiscBytes,
    ArrayElements,
    StringUnits,
    StorageBytes,
    Events,
}
