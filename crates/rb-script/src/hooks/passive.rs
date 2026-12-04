//! The queue passive hooks run on: off the turn path, one at a time, in the
//! order the events fired.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

enum Job {
    Run(Task),
    Settle(oneshot::Sender<()>),
}

/// A queue of passive handler runs. A task that drains it starts on the first
/// run submitted and ends when the queue is dropped.
pub struct PassiveQueue {
    tx: Mutex<Option<mpsc::UnboundedSender<Job>>>,
}

impl PassiveQueue {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            tx: Mutex::new(None),
        })
    }

    fn sender(&self) -> mpsc::UnboundedSender<Job> {
        let mut slot = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert_with(|| {
            let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
            tokio::spawn(async move {
                while let Some(job) = rx.recv().await {
                    match job {
                        Job::Run(task) => task.await,
                        Job::Settle(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            });
            tx
        })
        .clone()
    }

    /// Run `task` after the ones queued before it. Must be called inside a
    /// tokio runtime.
    pub fn submit(&self, task: impl Future<Output = ()> + Send + 'static) {
        let _ = self.sender().send(Job::Run(Box::pin(task)));
    }

    /// Wait until everything submitted so far has run.
    pub async fn settle(&self) {
        let queued = self.tx.lock().unwrap_or_else(|e| e.into_inner()).is_some();
        if !queued {
            return;
        }
        let (done, wait) = oneshot::channel();
        if self.sender().send(Job::Settle(done)).is_ok() {
            let _ = wait.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tasks_run_in_order_and_settle_waits_for_them() {
        let queue = PassiveQueue::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        for n in 0..5 {
            let log = log.clone();
            queue.submit(async move {
                // The first task is slowest: order must still hold.
                tokio::time::sleep(std::time::Duration::from_millis(5 - n)).await;
                log.lock().unwrap().push(n);
            });
        }
        queue.settle().await;
        assert_eq!(*log.lock().unwrap(), vec![0, 1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn settle_on_an_unused_queue_returns_at_once() {
        PassiveQueue::new().settle().await;
    }
}
