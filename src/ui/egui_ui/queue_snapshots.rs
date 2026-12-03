use std::ops::Range;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui;

use super::coalescing_worker::CoalescingWorker;
use crate::models::{QueueFailureKind, QueueSnapshot};
use crate::services::UrlQueueService;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct SnapshotRequest {
    pub range: Range<usize>,
    pub failures: Option<(Option<QueueFailureKind>, usize)>,
}

struct Job {
    sequence: u64,
    queue: Arc<UrlQueueService>,
    request: SnapshotRequest,
}

pub(super) struct QueueSnapshots {
    worker: CoalescingWorker<(), Job>,
    results: mpsc::Receiver<(u64, Result<QueueSnapshot, String>)>,
    last_request: Option<(SnapshotRequest, Instant)>,
    sequence: u64,
    waiting: bool,
    last_error: Option<String>,
}

impl QueueSnapshots {
    pub(super) fn new(ctx: egui::Context) -> Self {
        let (sender, results) = mpsc::channel();
        let worker = CoalescingWorker::new(move |job: Job| {
            let result = job
                .queue
                .snapshot_from_store(job.request.range, job.request.failures)
                .map_err(|error| error.to_string());
            if sender.send((job.sequence, result)).is_ok() {
                ctx.request_repaint();
            }
        });
        Self {
            worker,
            results,
            last_request: None,
            sequence: 0,
            waiting: false,
            last_error: None,
        }
    }

    pub(super) fn update(
        &mut self,
        ctx: &egui::Context,
        queue: &Arc<UrlQueueService>,
        request: SnapshotRequest,
        downloading: bool,
    ) -> Option<Result<QueueSnapshot, String>> {
        let mut updated = None;
        while let Ok((sequence, result)) = self.results.try_recv() {
            if sequence != self.sequence {
                continue;
            }
            self.waiting = false;
            if self
                .last_request
                .as_ref()
                .is_some_and(|(previous, _)| previous != &request)
            {
                continue;
            }
            match result {
                Ok(snapshot) => {
                    self.last_error = None;
                    updated = Some(Ok(snapshot));
                }
                Err(error) if self.last_error.as_ref() != Some(&error) => {
                    self.last_error = Some(error.clone());
                    updated = Some(Err(error));
                }
                Err(_) => {}
            }
        }

        let interval = if downloading {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(1)
        };
        let now = Instant::now();
        let due = self.last_request.as_ref().is_none_or(|(previous, time)| {
            previous != &request || (!self.waiting && now.duration_since(*time) >= interval)
        });
        if due {
            self.sequence = self.sequence.wrapping_add(1);
            self.waiting = true;
            self.last_request = Some((request.clone(), now));
            self.worker.submit(
                (),
                Job {
                    sequence: self.sequence,
                    queue: Arc::clone(queue),
                    request,
                },
            );
        } else if !self.waiting {
            if let Some((_, time)) = &self.last_request {
                ctx.request_repaint_after(interval.saturating_sub(now.duration_since(*time)));
            }
        }
        updated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scraper::ScraperRegistry;

    #[test]
    fn snapshot_counts_and_failures_arrive_from_the_worker() {
        let root = tempfile::tempdir().unwrap();
        let queue = Arc::new(UrlQueueService::with_registry_and_queue_path(
            ScraperRegistry::with_public_scrapers(),
            root.path().join("queue.sqlite3"),
        ));
        queue
            .mark_failed("https://example.test/failed", "Fixture")
            .unwrap();
        let context = egui::Context::default();
        let mut snapshots = QueueSnapshots::new(context.clone());
        let request = SnapshotRequest {
            range: 0..0,
            failures: Some((None, 0)),
        };
        assert!(snapshots
            .update(&context, &queue, request.clone(), false)
            .is_none());
        let deadline = Instant::now() + Duration::from_secs(3);
        let snapshot = loop {
            if let Some(result) = snapshots.update(&context, &queue, request.clone(), false) {
                break result.unwrap();
            }
            assert!(Instant::now() < deadline, "Queue snapshot did not arrive");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(snapshot.failed_total, 1);
        assert_eq!(snapshot.failed_preview[0].error, "Fixture");
    }
}
