//! A synthetic disc read holds the same drive reservation as navigation.
//! Only worker-generated run and index names are ever used in scratch.
use super::*;
use scryer_transcode_command::{DiscRead, ReaderKind};
use scryer_transcode_link::messages::{ReaderAttempt, Unreadable};
use scryer_transcode_optical::FakeRead;

impl Worker {
    pub(super) async fn read_disc(self: &Arc<Self>, h: &HeldJob, run: u32, read: &DiscRead, dir: &Path, report: &mut PassReport) -> PassEnd {
        let JobSource::Drive(source) = &h.source else { return PassEnd::PassRefused };
        let Some(inv) = self.inventory.clone() else { return PassEnd::PassReaderUnavailable };
        if read.readers.first() != Some(&ReaderKind::FreeMkv) {
            return PassEnd::PassReaderUnavailable;
        }
        let (source, files, stop) = (source.clone(), read.files.clone(), h.cancel.clone());
        let reader = match tokio::task::spawn_blocking(move || inv.fake_read(&source, files, || stop.is_cancelled())).await {
            Ok(Ok(reader)) => reader,
            Ok(Err(end)) => return end,
            Err(_) => return PassEnd::PassWorkerError,
        };
        let end = match self.copy_files(reader, h, run, read, dir, report).await {
            Ok(()) if report.unreadable.is_empty() => PassEnd::PassDone,
            Ok(()) => PassEnd::PassDiscUnreadable,
            Err(end) => end,
        };
        report.tried.push(ReaderAttempt { reader: ReaderKind::FreeMkv, end });
        end
    }

    async fn copy_files(
        self: &Arc<Self>,
        mut reader: FakeRead,
        h: &HeldJob,
        run: u32,
        read: &DiscRead,
        dir: &Path,
        report: &mut PassReport,
    ) -> Result<(), PassEnd> {
        let faults = &self.cfg.optical.faults;
        let total = read.files.iter().map(|file| file.length).sum::<u64>();
        let mut copied = 0;
        let mut last = None;
        let root = dir.to_owned();
        tokio::task::spawn_blocking(move || private_dir(&root)).await.map_err(|_| PassEnd::PassWorkerError)?.map_err(|_| PassEnd::PassScratchLow)?;
        for (index, file) in read.files.iter().enumerate() {
            let final_file = index + 1 == read.files.len();
            let index = index as u32;
            if let Some((at, gate)) = &faults.pause_before
                && *at == index
            {
                tokio::select! {
                    _ = h.cancel.cancelled() => return Err(PassEnd::PassCancelled),
                    ready = tokio::time::timeout(self.cfg.timeouts.pass_stall, gate.notified()) => ready.map_err(|_| PassEnd::PassStalled)?,
                }
            }
            if h.cancel.is_cancelled() {
                return Err(PassEnd::PassCancelled);
            }
            if faults.fail_at == Some(index) {
                return Err(PassEnd::PassReaderFailed);
            }
            let damaged = faults.damaged_prefix.get(&index).copied().unwrap_or(0);
            let path = dir.join(format!("stream-{index}"));
            let (worker, job, stop, length) = (self.clone(), h.job.clone(), h.cancel.clone(), file.length);
            let result = tokio::task::spawn_blocking(move || {
                let need = worker.cfg.scratch_floor_bytes.saturating_add(length);
                if sysinfo::disk_space(&worker.cfg.scratch).is_none_or(|(_, free)| free < need) {
                    return Err(PassEnd::PassScratchLow);
                }
                let output = std::fs::File::create_new(path).map_err(|_| PassEnd::PassReaderFailed)?;
                let bytes = reader.copy_file(index as usize, output, damaged, |done| {
                    if stop.is_cancelled() {
                        return Err(PassEnd::PassCancelled);
                    }
                    let bytes = copied + done;
                    let finished = final_file && done == length;
                    if last.is_none_or(|(previous, at): (u64, Instant)| {
                        bytes > previous && (finished || at.elapsed() >= Duration::from_secs(PROGRESS_NOTICE_EVERY_SECS))
                    }) {
                        worker.notify(Notice::PassProgress { job: job.clone(), run, encoded_us: 0, read_bytes: Some(bytes), total_bytes: Some(total) });
                        last = Some((bytes, Instant::now()));
                    }
                    Ok(())
                })?;
                Ok((reader, bytes, last))
            })
            .await
            .map_err(|_| PassEnd::PassWorkerError)??;
            let damaged;
            (reader, damaged, last) = result;
            copied += file.length;
            let retained = if faults.defer_file_events { copied } else { file.length };
            report.peak_scratch_bytes = report.peak_scratch_bytes.max(retained);
            if faults.unverified {
                report.unreadable.push(Unreadable { index, bytes: None });
            } else if damaged != 0 {
                report.unreadable.push(Unreadable { index, bytes: Some(damaged) });
            }
            if !faults.defer_file_events {
                self.upload_stream(h, run, index, dir, report).await?;
            }
        }
        drop(reader);
        if faults.defer_file_events {
            for index in 0..read.files.len() as u32 {
                self.upload_stream(h, run, index, dir, report).await?;
            }
        }
        Ok(())
    }

    async fn upload_stream(&self, h: &HeldJob, run: u32, index: u32, dir: &Path, report: &mut PassReport) -> Result<(), PassEnd> {
        if h.cancel.is_cancelled() {
            return Err(PassEnd::PassCancelled);
        }
        let path = dir.join(format!("stream-{index}"));
        let target = Target::Disc { run, index };
        tokio::select! {
            _ = h.cancel.cancelled() => return Err(PassEnd::PassCancelled),
            result = self.links.upload(&h.job, target, &path, &h.cancel, self.cfg.timeouts.pass_stall) => {
                if result.is_err() {
                    return Err(if h.cancel.is_cancelled() { PassEnd::PassCancelled } else { PassEnd::PassUploadFailed });
                }
            }
        }
        // The receiver has accepted the file even if local cleanup fails.
        report.reader = Some(ReaderKind::FreeMkv);
        tokio::fs::remove_file(path).await.map_err(|_| PassEnd::PassWorkerError)
    }
}
