use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::mpsc,
    time::Duration,
};

use crate::error::Result;

const WAITING_PER_THREAD: usize = 4;

#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) running: usize,
    pub(crate) waiting: usize,
}

pub(crate) fn map_in_order<I: Send, R: Send>(
    inputs: impl IntoIterator<Item = I>,
    work: impl Fn(I) -> Result<R> + Sync,
    take: impl FnMut(R) -> Result<()>,
) -> Result<()> {
    let waiting = rayon::current_num_threads().max(1) * WAITING_PER_THREAD;
    map_admitted(
        Limits {
            running: waiting,
            waiting,
        },
        inputs,
        |_, _| Some(()),
        work,
        take,
    )
}

pub(crate) fn map_admitted<I: Send, P: Send, R: Send>(
    limits: Limits,
    inputs: impl IntoIterator<Item = I>,
    mut admit: impl FnMut(&I, bool) -> Option<P>,
    work: impl Fn(I) -> Result<R> + Sync,
    mut take: impl FnMut(R) -> Result<()>,
) -> Result<()> {
    let work = &work;
    let mut inputs = inputs.into_iter().peekable();
    let (send, receive) = mpsc::channel();
    rayon::in_place_scope(|scope| {
        let mut finished = BTreeMap::new();
        let (mut started, mut taken, mut running) = (0, 0, 0);
        let mut refused = false;
        loop {
            while !refused
                && running < limits.running
                && started - taken < limits.waiting
                && let Some(input) = inputs.peek()
            {
                let Some(permit) = admit(input, running == 0) else {
                    refused = true;
                    break;
                };
                let input = inputs.next().expect("a peeked input");
                let send = send.clone();
                let at = started;
                scope.spawn(move |_| {
                    let result = catch_unwind(AssertUnwindSafe(|| work(input)));
                    drop(permit);
                    send.send((at, result))
                        .expect("the results outlive the work");
                });
                started += 1;
                running += 1;
            }
            let mut arrived = receive.try_recv().ok();
            if arrived.is_none() && !finished.contains_key(&taken) {
                if running == 0 {
                    return Ok(());
                }
                arrived = Some(next_finished(&receive));
            }
            while let Some((at, result)) = arrived {
                running -= 1;
                refused = false;
                finished.insert(at, result.unwrap_or_else(|panic| resume_unwind(panic)));
                arrived = receive.try_recv().ok();
            }
            if let Some(result) = finished.remove(&taken) {
                taken += 1;
                take(result?)?;
            }
        }
    })
}

fn next_finished<T>(receive: &mpsc::Receiver<T>) -> T {
    const IDLE: Duration = Duration::from_millis(1);
    while rayon::current_thread_index().is_some() {
        if let Ok(finished) = receive.try_recv() {
            return finished;
        }
        if rayon::yield_now() != Some(rayon::Yield::Executed)
            && let Ok(finished) = receive.recv_timeout(IDLE)
        {
            return finished;
        }
    }
    receive.recv().expect("work is running")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::error::Error;

    fn pool(threads: usize) -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("pool")
    }

    #[test]
    fn results_arrive_in_input_order_on_one_thread_and_on_many() {
        for threads in [1, 2, 5] {
            pool(threads).install(|| {
                let mut taken = Vec::new();
                map_in_order(
                    0..1_000_u64,
                    |value| {
                        if value % 7 == 0 {
                            std::thread::yield_now();
                        }
                        Ok(value * value)
                    },
                    |square| {
                        taken.push(square);
                        Ok(())
                    },
                )
                .expect("map");
                assert_eq!(
                    taken,
                    (0..1_000_u64)
                        .map(|value| value * value)
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[test]
    fn no_more_than_the_waiting_limit_is_ahead_of_the_taker() {
        let ahead = AtomicUsize::new(0);
        let most = AtomicUsize::new(0);
        pool(4).install(|| {
            map_admitted(
                Limits {
                    running: 8,
                    waiting: 5,
                },
                0..200,
                |_, _| {
                    let now = ahead.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    Some(())
                },
                Ok,
                |_: i32| {
                    ahead.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .expect("map");
        });
        assert_eq!(most.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn a_refused_input_waits_until_nothing_else_runs() {
        let mut lone = Vec::new();
        pool(3).install(|| {
            let mut taken = Vec::new();
            map_admitted(
                Limits {
                    running: 3,
                    waiting: 100,
                },
                [1, 2, 9, 3],
                |input, alone| {
                    if *input == 9 && alone {
                        lone.push(*input);
                    }
                    (*input != 9 || alone).then_some(())
                },
                Ok,
                |value: i32| {
                    taken.push(value);
                    Ok(())
                },
            )
            .expect("map");
            assert_eq!(taken, [1, 2, 9, 3]);
        });
        assert_eq!(lone, [9]);
    }

    #[test]
    fn the_first_failure_in_input_order_is_the_one_reported() {
        let mut taken = Vec::new();
        let failed = map_in_order(
            0..50,
            |value| match value {
                20 => Err(Error::Decode("twenty")),
                21.. => Err(Error::Decode("later")),
                _ => Ok(value),
            },
            |value| {
                taken.push(value);
                Ok(())
            },
        );
        assert!(matches!(failed, Err(Error::Decode("twenty"))));
        assert_eq!(taken, (0..20).collect::<Vec<_>>());
        let refused = map_in_order(0..50, Ok, |value| {
            if value == 3 {
                return Err(Error::Decode("taker"));
            }
            Ok(())
        });
        assert!(matches!(refused, Err(Error::Decode("taker"))));
    }

    #[test]
    #[should_panic(expected = "worker panicked")]
    fn a_panic_in_the_work_reaches_the_caller() {
        let _ = map_in_order(
            0..4,
            |value| {
                assert!(value != 2, "worker panicked");
                Ok(value)
            },
            |_| Ok(()),
        );
    }
}
