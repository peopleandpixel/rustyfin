use crate::{task_progress::TaskProgress, trickplay::Cancel};
use std::collections::HashMap;
use tokio::task::{Id, JoinSet};

pub(crate) struct Job<M, T> {
    pub video: M,
    pub counted: bool,
    pub work: std::pin::Pin<Box<dyn Future<Output = Result<T, String>> + Send>>,
}

pub(crate) struct Active<M>(HashMap<Id, (M, bool)>);

impl<M> Active<M> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn videos(&self) -> impl Iterator<Item = &M> {
        self.0.values().map(|(video, _)| video)
    }
}

pub(crate) trait Source {
    type Video;
    type Output: Send + 'static;

    /// None pauses dispatch until another video finishes.
    async fn next(
        &mut self,
        active: &Active<Self::Video>,
    ) -> Result<Option<Job<Self::Video, Self::Output>>, String>;
    async fn finish(
        &mut self,
        video: Self::Video,
        result: Result<Self::Output, String>,
    ) -> Result<u32, String>;
}

/// After Stop or a fatal error, finish every active writer before returning.
pub(crate) async fn run(
    cancel: &Cancel,
    progress: &TaskProgress,
    (mut done, total): (usize, usize),
    limit: usize,
    source: &mut impl Source,
) -> Result<u32, String> {
    let mut running = JoinSet::new();
    let mut active = Active(HashMap::new());
    let mut error = None;
    let mut made = 0;
    progress.report_count(done, total);
    loop {
        while error.is_none() && running.len() < limit && !cancel.is_cancelled() {
            let job = match source.next(&active).await {
                Ok(Some(job)) => job,
                Ok(None) => break,
                Err(e) => {
                    error = Some(e);
                    break;
                }
            };
            // Stop may have arrived during the file or database lookup.
            if cancel.is_cancelled() {
                break;
            }
            let task = running.spawn(job.work);
            active.0.insert(task.id(), (job.video, job.counted));
        }
        let Some(joined) = running.join_next_with_id().await else {
            break;
        };
        let (id, result) = match joined {
            Ok(pair) => pair,
            Err(e) => (e.id(), Err(format!("image job failed: {e}"))),
        };
        let (video, counted) = active.0.remove(&id).expect("each task has a video");
        if !counted {
            done += 1;
            progress.report_count(done.min(total), total);
        }
        match source.finish(video, result).await {
            Ok(n) => made += n,
            Err(e) => {
                error.get_or_insert(e);
            }
        }
    }
    error.map_or(Ok(made), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Videos {
        stop: Option<Cancel>,
        finished: Vec<usize>,
        lookups: usize,
        looking: std::sync::Arc<Notify>,
    }

    impl Source for Videos {
        type Video = usize;
        type Output = u32;

        async fn next(
            &mut self,
            active: &Active<usize>,
        ) -> Result<Option<Job<usize, u32>>, String> {
            if let Some(cancel) = &self.stop {
                self.looking.notify_one();
                cancel.cancelled().await;
            }
            if self.lookups == 2 {
                assert_eq!(active.videos().count(), 2);
                return Err("lookup failed".into());
            }
            self.lookups += 1;
            Ok(Some(Job {
                video: self.lookups,
                counted: self.lookups == 1,
                work: Box::pin(async {
                    tokio::task::yield_now().await;
                    Ok(1)
                }),
            }))
        }

        async fn finish(
            &mut self,
            video: usize,
            result: Result<u32, String>,
        ) -> Result<u32, String> {
            self.finished.push(video);
            result
        }
    }

    #[tokio::test]
    async fn stop_during_lookup_prevents_launch() {
        let cancel = Cancel::new();
        let progress = TaskProgress::new();
        let mut videos = Videos {
            stop: Some(cancel.clone()),
            ..Default::default()
        };
        let looking = std::sync::Arc::clone(&videos.looking);
        let stop = async {
            looking.notified().await;
            cancel.cancel();
        };
        let (_, made) = tokio::join!(stop, run(&cancel, &progress, (0, 1), 1, &mut videos));
        assert_eq!(made.unwrap(), 0);
        assert!(videos.finished.is_empty());
    }

    #[tokio::test]
    async fn lookup_error_drains_writers_and_counts_retries_once() {
        let progress = TaskProgress::new();
        let mut videos = Videos::default();
        let result = run(&Cancel::new(), &progress, (1, 4), 3, &mut videos).await;
        assert_eq!(result.unwrap_err(), "lookup failed");
        videos.finished.sort();
        assert_eq!(videos.finished, [1, 2]);
        assert_eq!(progress.get(), Some(50.0));
    }
}
