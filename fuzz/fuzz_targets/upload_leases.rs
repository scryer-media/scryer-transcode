//! Sequences of upload calls on the core's lease record: blocks admitted,
//! written or dropped unwritten, finishes sealed, committed or dropped, and
//! the job granted again or ended, in any order. Nothing panics, the state
//! a job keeps stays within its caps, its pending-block count matches what
//! its targets hold, and an empty video segment never seals.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::accept::{
    Authorized, Block, JobGrant, Leases, MAX_JOB_PENDING_BLOCKS, MAX_JOB_TARGETS, MAX_PENDING_BLOCKS, Sealed, UploadLease, UploadLimits,
};
use scryer_transcode_link::api::{Route, Target};
use scryer_transcode_link::messages::UploadFinish;

const W: &str = "worker";
const JOB: &str = "job";
const WINDOW: u64 = 4096;
const PER_WORKER: u64 = 1 << 16;

fn grant(l: &Leases, budget: u64) {
    l.grant(W, JobGrant { job: JOB.into(), handle: "src".into(), size: 1 << 20, output_budget: budget });
    l.allow_run(W, JOB, 0);
    l.allow_run(W, JOB, 1);
}

fn lease(l: &Leases, target: Target) -> Option<UploadLease> {
    match l.authorize(W, Route::UploadFinish { job: JOB.into(), target }) {
        Ok(Authorized::UploadFinish { upload }) => Some(upload),
        _ => None,
    }
}

fn target(b: u8) -> Target {
    match b % 8 {
        0 => Target::Side { run: (b >> 3) as u32 % 2 },
        n => Target::Video { run: (b >> 7) as u32, index: n as u32 + (b as u32 >> 3) % 4 * 1000 },
    }
}

fuzz_target!(|data: &[u8]| {
    let l = Leases::new(UploadLimits { window: WINDOW, per_worker: PER_WORKER });
    grant(&l, 1 << 15);
    let mut blocks: Vec<Block> = Vec::new();
    let mut seals: Vec<Sealed> = Vec::new();
    for op in data.chunks_exact(5) {
        let n = u16::from_be_bytes([op[2], op[3]]) as u64;
        match op[0] % 9 {
            0 | 1 => {
                let Some(up) = lease(&l, target(op[1])) else { continue };
                let len = 1 + op[4] as u64 % 64;
                if let Ok(b) = l.admit(&up, n % (2 * WINDOW), len) {
                    blocks.push(b);
                }
            }
            2 | 3 if !blocks.is_empty() => {
                let b = blocks.swap_remove(op[1] as usize % blocks.len());
                if op[0] % 9 == 2 { b.written() } else { drop(b) }
            }
            4 => {
                let Some(up) = lease(&l, target(op[1])) else { continue };
                if let Ok(s) = l.seal(&up, &UploadFinish { size: n % (2 * WINDOW), crc: 0, blake3: (op[4] & 2 != 0).then_some([op[3]; 32]) }) {
                    assert!(s.size() > 0 || matches!(up.target(), Target::Side { .. }), "an empty video segment sealed");
                    seals.push(s);
                }
            }
            5 | 6 if !seals.is_empty() => {
                let s = seals.swap_remove(op[1] as usize % seals.len());
                if op[0] % 9 == 5 {
                    let _ = l.commit(s, || {
                        if op[4] & 1 == 0 { Ok(()) } else { Err(scryer_transcode_link::LinkError::new(scryer_transcode_link::ErrorKind::Io, "rename")) }
                    });
                } else {
                    drop(s);
                }
            }
            7 => grant(&l, if op[1] & 1 == 0 { 1 << 15 } else { n.max(1) }),
            8 => l.end(W, JOB),
            _ => {}
        }
        if let Some(c) = l.upload_counts(W, JOB) {
            assert!(c.targets <= MAX_JOB_TARGETS, "{c:?}");
            // A block at the bytes received in order is exempt from the
            // pending caps, and a target can hold only one such block.
            assert!(c.most_on_one_target <= MAX_PENDING_BLOCKS + 1, "{c:?}");
            assert!(c.pending_blocks <= MAX_JOB_PENDING_BLOCKS + c.targets, "{c:?}");
            assert!(c.bytes <= PER_WORKER, "{c:?}");
        }
    }
});
