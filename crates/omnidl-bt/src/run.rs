//! One run of a torrent task: metadata, the add, then watching it until it is done, the seeding
//! policy is met, or the run is cancelled.

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

use librqbit::{
    AddTorrent, AddTorrentOptions, ManagedTorrent, Session, TorrentStatsState, limits::LimitsConfig,
};
use omnidl_core::{Error, ErrorCode, Job, Outcome, ResumeState, Segment, now_ms};

use crate::{Active, BtEngine, Fetched, Source, bps, failure, meta::Meta};

/// How often the torrent's statistics are read.
const TICK: Duration = Duration::from_millis(500);
/// How often the uploaded total is saved while the task runs.
const SAVE_EVERY: Duration = Duration::from_secs(30);

pub(crate) async fn run(engine: &BtEngine, job: Job) -> Outcome {
    let session = match engine.session().await {
        Ok(s) => s,
        Err(e) => return Outcome::Failed(e, None),
    };
    let fetched = match metadata(engine, &session, &job).await {
        Ok(Some(f)) => f,
        Ok(None) => {
            engine.pending_files.lock().remove(&job.id);
            if job.start_seeding
                && let Some(r) = job.resume
            {
                return Outcome::Completed {
                    file_name: r.file_name,
                    total: r.total.unwrap_or(0),
                };
            }
            return Outcome::Stopped(ResumeState::default());
        }
        Err(e) => {
            engine.pending_files.lock().remove(&job.id);
            return Outcome::Failed(e, None);
        }
    };
    let meta = match Meta::parse(&fetched.bytes) {
        Ok(m) => m,
        Err(e) => {
            engine.pending_files.lock().remove(&job.id);
            return Outcome::Failed(e, None);
        }
    };
    let source = Source::parse(&job.source).ok();
    let fallback = source.as_ref().map_or_else(
        || meta.info_hash.clone(),
        |s| s.fallback_name(&meta.info_hash),
    );
    let layout = meta.layout(&fallback);
    // Indices out of range (a hand-edited database) are dropped; none left means all.
    let pending = engine.pending_files.lock().remove(&job.id);
    let only: Option<Vec<usize>> = pending
        .map(|s| {
            let mut v: Vec<usize> = s.into_iter().filter(|&i| i < meta.files.len()).collect();
            v.sort_unstable();
            v
        })
        .or_else(|| {
            job.options.only_files.as_ref().map(|o| {
                o.iter()
                    .copied()
                    .filter(|&i| i < meta.files.len())
                    .collect()
            })
        })
        .filter(|o| !o.is_empty());
    let size = meta.size(only.as_deref());
    let mut state = ResumeState {
        file_name: layout.name.clone(),
        total: Some(size),
        resumable: true,
        segments: segment(size, job.progress.downloaded().min(size)),
        completed_at: job.resume.as_ref().and_then(|r| r.completed_at),
        ..Default::default()
    };
    if let Err(e) = job.checkpoint.started(&state).await {
        return Outcome::Failed(e, None);
    }

    let busy = engine
        .running
        .lock()
        .iter()
        .any(|(id, a)| *id != job.id && a.handle.info_hash().as_string() == meta.info_hash);
    if busy {
        let e = Error::new(
            ErrorCode::InvalidRequest,
            "another task is already downloading this torrent",
        );
        return Outcome::Failed(e, Some(state));
    }
    let folder = match &layout.subfolder {
        Some(sub) => job.save_dir.join(sub),
        None => job.save_dir.clone(),
    };
    let mut peers = fetched.peers.clone();
    match &source {
        Some(s) => peers.extend(engine.peers_for(s)),
        None => peers.extend(&engine.config.extra_peers),
    }
    let options = AddTorrentOptions {
        // Existing files are checked and kept: that is how a task resumes.
        overwrite: true,
        output_folder: Some(folder.to_string_lossy().into_owned()),
        only_files: only.clone(),
        initial_peers: Some(peers),
        // Besides the torrent's own; never for a private one (BEP 27).
        trackers: (!meta.private).then(|| engine.extra_trackers()),
        ratelimits: LimitsConfig {
            download_bps: bps(job.options.speed_limit),
            upload_bps: None,
        },
        ..Default::default()
    };
    let added = tokio::select! {
        _ = job.cancel.cancelled() => {
            engine.pending_files.lock().remove(&job.id);
            return if job.start_seeding {
                Outcome::Completed {
                    file_name: state.file_name,
                    total: state.total.unwrap_or(size),
                }
            } else {
                Outcome::Stopped(state)
            };
        }
        r = session.add_torrent(AddTorrent::from_bytes(fetched.bytes.clone()), Some(options)) => r,
    };
    let handle = match added.map(|r| r.into_handle()) {
        Ok(Some(h)) => h,
        Ok(None) => {
            engine.pending_files.lock().remove(&job.id);
            let e = Error::new(ErrorCode::Internal, "the torrent was not added");
            return Outcome::Failed(e, Some(state));
        }
        Err(e) => {
            engine.pending_files.lock().remove(&job.id);
            return Outcome::Failed(failure(e), Some(state));
        }
    };
    let wake = Arc::new(tokio::sync::Notify::new());
    engine.running.lock().insert(
        job.id,
        Active {
            handle: handle.clone(),
            wake: wake.clone(),
            only_files: only,
        },
    );
    let outcome = watch(engine, &session, &handle, &wake, &job, &meta, &mut state).await;
    engine.running.lock().remove(&job.id);
    engine.pending_files.lock().remove(&job.id);
    if let Err(e) = session.delete(handle.id().into(), false).await {
        tracing::warn!("removing torrent {}: {e:#}", meta.info_hash);
    }
    match outcome {
        Watched::Done => Outcome::Completed {
            file_name: state.file_name,
            total: state.total.unwrap_or(size),
        },
        Watched::Cancelled => Outcome::Stopped(state),
        Watched::Failed(e) => Outcome::Failed(e, Some(state)),
    }
}

/// The task's saved metadata, or else fetched and saved; `None` when cancelled meanwhile.
async fn metadata(
    engine: &BtEngine,
    session: &Arc<Session>,
    job: &Job,
) -> omnidl_core::Result<Option<Fetched>> {
    let path = engine.torrent_path(job.id);
    if let Ok(bytes) = tokio::fs::read(&path).await {
        return Ok(Some(Fetched {
            bytes: bytes.into(),
            peers: Vec::new(),
        }));
    }
    let source = Source::parse(&job.source)?;
    let fetched = tokio::select! {
        _ = job.cancel.cancelled() => return Ok(None),
        r = engine.fetch(session, &source) => r?,
    };
    Meta::parse(&fetched.bytes)?;
    tokio::fs::create_dir_all(&engine.config.state_dir)
        .await
        .map_err(|e| Error::io(&e, engine.config.state_dir.display()))?;
    tokio::fs::write(&path, &fetched.bytes)
        .await
        .map_err(|e| Error::io(&e, path.display()))?;
    Ok(Some(fetched))
}

enum Watched {
    /// Downloaded, and seeded as long as the policy asks.
    Done,
    Cancelled,
    Failed(Error),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Downloading,
    Seeding,
}

async fn watch(
    engine: &BtEngine,
    session: &Arc<Session>,
    handle: &Arc<ManagedTorrent>,
    wake: &Arc<tokio::sync::Notify>,
    job: &Job,
    meta: &Meta,
    state: &mut ResumeState,
) -> Watched {
    let base_uploaded = job.progress.uploaded();
    let mut phase = if job.start_seeding {
        Phase::Seeding
    } else {
        Phase::Downloading
    };
    let mut saved = Instant::now();
    // The session's download limit follows the global one (it applies to every torrent).
    let mut download_limit = None;
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = job.cancel.cancelled() => break,
            _ = wake.notified() => {}
            _ = tick.tick() => {}
        }
        let mut s = handle.stats();
        if matches!(s.state, TorrentStatsState::Error) {
            let message = s.error.unwrap_or_else(|| "the torrent stopped".into());
            return Watched::Failed(Error::new(ErrorCode::Io, message));
        }
        let live = matches!(s.state, TorrentStatsState::Live);
        let pending = if live {
            engine.pending_files.lock().remove(&job.id)
        } else {
            None
        };
        if let Some(pending) = pending {
            let valid: HashSet<usize> = pending
                .into_iter()
                .filter(|&i| i < meta.files.len())
                .collect();
            if !valid.is_empty()
                && let Err(e) = session.update_only_files(handle, &valid).await
            {
                tracing::warn!("task {}: updating files: {e:#}", job.id);
            }
            s = handle.stats();
        }
        // Use exact selected-file sizes so partial-torrent totals don't include boundary piece
        // overlap from unselected adjacent files.
        let only = engine
            .running
            .lock()
            .get(&job.id)
            .and_then(|a| a.only_files.clone());
        let total = meta.size(only.as_deref());
        let have = if live && s.file_progress.len() == meta.files.len() {
            s.file_progress
                .iter()
                .enumerate()
                .filter(|(i, _)| only.as_deref().is_none_or(|o| o.contains(i)))
                .map(|(_, &done)| done)
                .sum::<u64>()
                .min(total)
        } else {
            s.progress_bytes.min(total)
        };
        let uploaded = base_uploaded + s.uploaded_bytes;
        // While hash-checking a torrent that started directly in seeding, keep its finished counts
        // instead of flashing 0% progress.
        if live || phase == Phase::Downloading {
            job.progress.set_total(Some(total));
            job.progress.set_downloaded(have);
            state.total = Some(total);
            state.segments = segment(total, have);
        }
        job.progress.set_uploaded(uploaded);
        job.progress
            .set_connections(s.live.as_ref().map_or(0, |l| l.snapshot.peer_stats.live));

        let global = job.global_limit.rate();
        if global != download_limit {
            session.ratelimits.set_download_bps(bps(global));
            download_limit = global;
        }

        if live {
            match phase {
                Phase::Downloading if s.finished => {
                    let since = *state.completed_at.get_or_insert_with(now_ms);
                    if job.options.seed_done(uploaded, total, Some(since)) {
                        return Watched::Done;
                    }
                    phase = Phase::Seeding;
                    if let Err(e) = job.checkpoint.seeding(state).await {
                        tracing::warn!("task {}: {e}", job.id);
                    }
                }
                Phase::Seeding if !s.finished => {
                    // More files were chosen while seeding, or local pieces were missing.
                    phase = Phase::Downloading;
                    state.completed_at = None;
                    if let Err(e) = job.checkpoint.downloading(state).await {
                        tracing::warn!("task {}: {e}", job.id);
                    }
                }
                Phase::Seeding => {
                    let since = *state.completed_at.get_or_insert_with(now_ms);
                    if job.options.seed_done(uploaded, total, Some(since)) {
                        return Watched::Done;
                    }
                }
                Phase::Downloading => {}
            }
        }
        if saved.elapsed() >= SAVE_EVERY {
            saved = Instant::now();
            if let Err(e) = job.checkpoint.save(state).await {
                tracing::warn!("task {}: {e}", job.id);
            }
        }
    }
    match phase {
        Phase::Seeding => Watched::Done,
        Phase::Downloading => Watched::Cancelled,
    }
}

/// A torrent's progress as one segment (pieces arrive in any order; the details panel shows
/// files instead).
fn segment(total: u64, have: u64) -> Vec<Segment> {
    if total == 0 {
        return Vec::new();
    }
    vec![Segment {
        start: 0,
        end: Some(total - 1),
        downloaded: have,
    }]
}

#[cfg(test)]
mod tests {
    use omnidl_core::JobOptions;

    use super::*;

    #[test]
    fn applies_the_seeding_policy() {
        let o = |ratio, minutes| JobOptions {
            seed_ratio: ratio,
            seed_minutes: minutes,
            ..Default::default()
        };
        let now = now_ms();
        assert!(!o(1.5, 0).seed_done(100, 100, Some(now)));
        assert!(o(1.5, 0).seed_done(150, 100, Some(now)));
        assert!(!o(0.0, 0).seed_done(1 << 40, 100, Some(0)), "no limit");
        assert!(!o(0.0, 60).seed_done(0, 100, Some(now)));
        assert!(o(0.0, 60).seed_done(0, 100, Some(now - 3_600_000)));
        assert!(
            o(2.0, 60).seed_done(0, 100, Some(now - 3_600_000)),
            "either limit"
        );
        assert!(
            JobOptions {
                seeding: false,
                ..o(0.0, 0)
            }
            .seed_done(0, 100, Some(now)),
            "seeding disabled"
        );
    }
}
