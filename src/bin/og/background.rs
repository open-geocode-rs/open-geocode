use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use anyhow::{Result, anyhow};

use crate::job::cancelled;

pub(crate) struct Background<T> {
    name: &'static str,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<T>>>,
}

impl<T: Send + 'static> Background<T> {
    pub(crate) fn spawn(
        name: &'static str,
        run: impl FnOnce(&Arc<AtomicBool>) -> Result<T> + Send + 'static,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = {
            let cancel = Arc::clone(&cancel);
            thread::spawn(move || run(&cancel))
        };
        Self {
            name,
            cancel,
            handle: Some(handle),
        }
    }
}

impl<T> Background<T> {
    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub(crate) fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(crate) fn take(&mut self) -> Option<Result<T>> {
        if !self.is_finished() {
            return None;
        }
        self.join()
    }

    pub(crate) fn stop(&mut self) -> Result<()> {
        self.cancel();
        match self.join() {
            Some(Err(error)) if !cancelled(&error) => {
                Err(error.context(format!("the {} failed before it stopped", self.name)))
            }
            _ => Ok(()),
        }
    }

    fn join(&mut self) -> Option<Result<T>> {
        let handle = self.handle.take()?;
        Some(
            handle
                .join()
                .unwrap_or_else(|_| Err(anyhow!("the {} stopped unexpectedly", self.name))),
        )
    }
}

impl<T> Drop for Background<T> {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("Error: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::bail;

    use super::*;

    #[test]
    fn a_job_that_stops_when_asked_is_no_error() {
        let mut job = Background::<()>::spawn("build", |cancel| {
            while !cancel.load(Ordering::Relaxed) {
                thread::yield_now();
            }
            Err(open_geocode::Error::Cancelled.into())
        });
        job.stop().expect("a cancelled job stopped as asked");
    }

    #[test]
    fn a_dropped_job_prints_why_it_failed() {
        const CHILD: &str = "OG_TEST_DROPS_A_FAILED_JOB";
        if std::env::var_os(CHILD).is_some() {
            drop(Background::<()>::spawn("build", |_| bail!("disk full")));
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().expect("this test binary"))
            .args([
                "--exact",
                "background::tests::a_dropped_job_prints_why_it_failed",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("run this test alone");
        assert_eq!(
            String::from_utf8(child.stderr).expect("UTF-8 errors"),
            "Error: the build failed before it stopped: disk full\n"
        );
    }
}
