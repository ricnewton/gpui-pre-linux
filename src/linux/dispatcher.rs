use calloop::{
    EventLoop, PostAction,
    channel::{self, Sender},
    timer::TimeoutAction,
};
use gpui_util::ResultExt;

use std::{mem::MaybeUninit, thread, time::Duration};

use gpui::{
    PlatformDispatcher, Priority, PriorityQueueReceiver, PriorityQueueSender, RunnableVariant,
    profiler,
};

struct TimerAfter {
    duration: Duration,
    runnable: RunnableVariant,
}

pub(crate) struct LinuxDispatcher {
    main_sender: PriorityQueueCalloopSender<RunnableVariant>,
    timer_sender: Sender<TimerAfter>,
    background_sender: PriorityQueueSender<RunnableVariant>,
    _background_threads: Vec<thread::JoinHandle<()>>,
    main_thread_id: thread::ThreadId,
}

const MIN_THREADS: usize = 2;

fn worker_count(available: usize, limit: Option<super::BackgroundThreadLimit>) -> usize {
    let default = available.max(MIN_THREADS);
    limit.map_or(default, |limit| default.min(limit.get()))
}

impl LinuxDispatcher {
    pub fn new(
        main_sender: PriorityQueueCalloopSender<RunnableVariant>,
        limit: Option<super::BackgroundThreadLimit>,
    ) -> Self {
        let available = std::thread::available_parallelism().map_or(MIN_THREADS, |i| i.get());
        Self::with_thread_count(main_sender, worker_count(available, limit))
    }

    fn with_thread_count(
        main_sender: PriorityQueueCalloopSender<RunnableVariant>,
        thread_count: usize,
    ) -> Self {
        let (background_sender, background_receiver) = PriorityQueueReceiver::new();

        let mut background_threads = (0..thread_count)
            .map(|i| {
                let receiver: PriorityQueueReceiver<RunnableVariant> = background_receiver.clone();
                std::thread::Builder::new()
                    .name(format!("Worker-{i}"))
                    .spawn(move || {
                        for runnable in receiver.iter() {
                            let location = runnable.metadata().location;
                            let spawned = runnable.metadata().spawned;
                            profiler::update_running_task(spawned, location);
                            runnable.run();
                            profiler::save_task_timing();
                        }
                    })
                    .unwrap()
            })
            .collect::<Vec<_>>();

        let (timer_sender, timer_channel) = calloop::channel::channel::<TimerAfter>();
        let timer_thread = std::thread::Builder::new()
            .name("Timer".to_owned())
            .spawn(move || {
                let mut event_loop: EventLoop<()> =
                    EventLoop::try_new().expect("Failed to initialize timer loop!");

                let handle = event_loop.handle();
                let timer_handle = event_loop.handle();
                let signal = event_loop.get_signal();
                handle
                    .insert_source(timer_channel, move |e, _, _| {
                        // The dispatcher owning the sender is gone; timers already
                        // scheduled would run tasks nothing can observe.
                        if let channel::Event::Closed = e {
                            signal.stop();
                        }
                        if let channel::Event::Msg(timer) = e {
                            let mut runnable = Some(timer.runnable);
                            timer_handle
                                .insert_source(
                                    calloop::timer::Timer::from_duration(timer.duration),
                                    move |_, _, _| {
                                        if let Some(runnable) = runnable.take() {
                                            let location = runnable.metadata().location;
                                            let spawned = runnable.metadata().spawned;
                                            profiler::update_running_task(spawned, location);
                                            runnable.run();
                                            profiler::save_task_timing();
                                        }
                                        TimeoutAction::Drop
                                    },
                                )
                                .expect("Failed to start timer");
                        }
                    })
                    .expect("Failed to start timer thread");

                event_loop.run(None, &mut (), |_| {}).log_err();
            })
            .unwrap();

        background_threads.push(timer_thread);

        Self {
            main_sender,
            timer_sender,
            background_sender,
            _background_threads: background_threads,
            main_thread_id: thread::current().id(),
        }
    }
}

impl PlatformDispatcher for LinuxDispatcher {
    fn is_main_thread(&self) -> bool {
        thread::current().id() == self.main_thread_id
    }

    fn dispatch(&self, runnable: RunnableVariant, priority: Priority) {
        self.background_sender
            .send(priority, runnable)
            .unwrap_or_else(|_| panic!("blocking sender returned without value"));
    }

    fn dispatch_on_main_thread(&self, runnable: RunnableVariant, priority: Priority) {
        self.main_sender
            .send(priority, runnable)
            .unwrap_or_else(|runnable| {
                // NOTE: Runnable may wrap a Future that is !Send.
                //
                // This is usually safe because we only poll it on the main thread.
                // However if the send fails, we know that:
                // 1. main_receiver has been dropped (which implies the app is shutting down)
                // 2. we are on a background thread.
                // It is not safe to drop something !Send on the wrong thread, and
                // the app will exit soon anyway, so we must forget the runnable.
                std::mem::forget(runnable);
            });
    }

    fn dispatch_after(&self, duration: Duration, runnable: RunnableVariant) {
        if let Err(err) = self.timer_sender.send(TimerAfter { duration, runnable }) {
            // The timer thread has shut down. Dropping a scheduled runnable cancels its task
            // and makes the next poll of any awaiter panic. Leaking leaves the task pending,
            // which is acceptable during shutdown.
            std::mem::forget(err);
        }
    }

    fn spawn_realtime(&self, f: Box<dyn FnOnce() + Send>) {
        std::thread::spawn(move || {
            // SAFETY: always safe to call
            let thread_id = unsafe { libc::pthread_self() };

            let policy = libc::SCHED_FIFO;
            let sched_priority = 65;

            // SAFETY: all sched_param members are valid when initialized to zero.
            let mut sched_param =
                unsafe { MaybeUninit::<libc::sched_param>::zeroed().assume_init() };
            sched_param.sched_priority = sched_priority;
            // SAFETY: sched_param is a valid initialized structure
            let result = unsafe { libc::pthread_setschedparam(thread_id, policy, &sched_param) };
            if result != 0 {
                log::warn!("failed to set realtime thread priority");
            }

            f();
        });
    }
}

pub struct PriorityQueueCalloopSender<T> {
    sender: PriorityQueueSender<T>,
    ping: calloop::ping::Ping,
}

impl<T> PriorityQueueCalloopSender<T> {
    fn new(tx: PriorityQueueSender<T>, ping: calloop::ping::Ping) -> Self {
        Self { sender: tx, ping }
    }

    fn send(&self, priority: Priority, item: T) -> Result<(), gpui::queue::SendError<T>> {
        let res = self.sender.send(priority, item);
        if res.is_ok() {
            self.ping.ping();
        }
        res
    }
}

impl<T> Drop for PriorityQueueCalloopSender<T> {
    fn drop(&mut self) {
        self.ping.ping();
    }
}

pub struct PriorityQueueCalloopReceiver<T> {
    receiver: PriorityQueueReceiver<T>,
    source: calloop::ping::PingSource,
    ping: calloop::ping::Ping,
}

impl<T> PriorityQueueCalloopReceiver<T> {
    pub fn new() -> (PriorityQueueCalloopSender<T>, Self) {
        let (ping, source) = calloop::ping::make_ping().expect("Failed to create a Ping.");

        let (tx, rx) = PriorityQueueReceiver::new();

        (
            PriorityQueueCalloopSender::new(tx, ping.clone()),
            Self {
                receiver: rx,
                source,
                ping,
            },
        )
    }
}

use calloop::channel::Event;

#[derive(Debug)]
pub struct ChannelError(calloop::ping::PingError);

impl std::fmt::Display for ChannelError {
    #[cfg_attr(feature = "nightly_coverage", coverage(off))]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for ChannelError {
    #[cfg_attr(feature = "nightly_coverage", coverage(off))]
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl<T> calloop::EventSource for PriorityQueueCalloopReceiver<T> {
    type Event = Event<T>;
    type Metadata = ();
    type Ret = ();
    type Error = ChannelError;

    fn process_events<F>(
        &mut self,
        readiness: calloop::Readiness,
        token: calloop::Token,
        mut callback: F,
    ) -> Result<calloop::PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        let mut clear_readiness = false;
        let mut disconnected = false;

        let action = self
            .source
            .process_events(readiness, token, |(), &mut ()| {
                let mut is_empty = true;

                let receiver = self.receiver.clone();
                for runnable in receiver.try_iter() {
                    match runnable {
                        Ok(r) => {
                            callback(Event::Msg(r), &mut ());
                            is_empty = false;
                        }
                        Err(_) => {
                            disconnected = true;
                        }
                    }
                }

                if disconnected {
                    callback(Event::Closed, &mut ());
                }

                if is_empty {
                    clear_readiness = true;
                }
            })
            .map_err(ChannelError)?;

        if disconnected {
            Ok(PostAction::Remove)
        } else if clear_readiness {
            Ok(action)
        } else {
            // Re-notify the ping source so we can try again.
            self.ping.ping();
            Ok(PostAction::Continue)
        }
    }

    fn register(
        &mut self,
        poll: &mut calloop::Poll,
        token_factory: &mut calloop::TokenFactory,
    ) -> calloop::Result<()> {
        self.source.register(poll, token_factory)
    }

    fn reregister(
        &mut self,
        poll: &mut calloop::Poll,
        token_factory: &mut calloop::TokenFactory,
    ) -> calloop::Result<()> {
        self.source.reregister(poll, token_factory)
    }

    fn unregister(&mut self, poll: &mut calloop::Poll) -> calloop::Result<()> {
        self.source.unregister(poll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_worker_ceiling_preserves_default_and_minimum() {
        use super::super::BackgroundThreadLimit;
        assert!(BackgroundThreadLimit::new(0).is_err());
        assert!(BackgroundThreadLimit::new(1).is_err());
        let four = Some(BackgroundThreadLimit::new(4).unwrap());
        for (available, expected) in [(1, 2), (2, 2), (4, 4), (32, 4)] {
            assert_eq!(worker_count(available, four), expected);
            assert_eq!(worker_count(available, None), available.max(2));
        }
    }

    #[test]
    fn four_workers_progress_while_two_jobs_are_held_and_all_threads_join() {
        use std::sync::{Arc, mpsc};
        let (main_sender, _main_receiver) = PriorityQueueCalloopReceiver::new();
        let dispatcher = Arc::new(LinuxDispatcher::with_thread_count(main_sender, 4));
        let executor = gpui::BackgroundExecutor::new(dispatcher.clone());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let mut releases = Vec::new();
        for index in 0..2 {
            let (release_tx, release_rx) = mpsc::channel();
            releases.push(release_tx);
            let entered = entered_tx.clone();
            let done = done_tx.clone();
            executor
                .spawn(async move {
                    entered.send((index, thread::current().id())).unwrap();
                    let _ = release_rx.recv();
                    done.send(index).unwrap();
                })
                .detach();
        }
        let proof = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let first = entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let second = entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_ne!(first.0, second.0);
            assert_ne!(first.1, second.1);
            let (progress_tx, progress_rx) = mpsc::channel();
            executor
                .spawn(async move {
                    let _ = progress_tx.send(thread::current().id());
                })
                .detach();
            let progress = progress_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_ne!(progress, first.1);
            assert_ne!(progress, second.1);
            assert!(
                done_rx.try_recv().is_err(),
                "held jobs must not have been released"
            );
            println!("held={first:?},{second:?}; independent_progress={progress:?}");
        }));
        // Release every held job even when the progress assertion fails, before any join.
        for release in releases {
            let _ = release.send(());
        }
        let mut completed = vec![
            done_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            done_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        ];
        completed.sort_unstable();
        assert_eq!(completed, vec![0, 1]);
        drop(executor);
        let mut dispatcher = match Arc::try_unwrap(dispatcher) {
            Ok(dispatcher) => dispatcher,
            Err(_) => panic!("executor retained dispatcher after task completion"),
        };
        let handles = std::mem::take(&mut dispatcher._background_threads);
        let count = handles.len();
        drop(dispatcher); // Close both queues before joining, without changing production Drop.
        let joined = handles
            .into_iter()
            .map(|handle| handle.join())
            .collect::<Vec<_>>();
        assert!(
            joined.iter().all(Result::is_ok),
            "every owned thread joined; a worker panicked"
        );
        println!("released=[0,1]; joined_threads={count}");
        if let Err(panic) = proof {
            std::panic::resume_unwind(panic);
        }
        assert_eq!(count, 5, "four workers plus timer");
        println!("released=[0,1]; joined_workers=4; joined_timer=1");
    }

    #[test]
    fn two_worker_ceiling_queues_then_completes_after_explicit_release() {
        use std::sync::{Arc, mpsc};
        let (main_sender, _main_receiver) = PriorityQueueCalloopReceiver::new();
        let dispatcher = Arc::new(LinuxDispatcher::with_thread_count(main_sender, 2));
        let executor = gpui::BackgroundExecutor::new(dispatcher.clone());
        let (entered_tx, entered_rx) = mpsc::channel();
        let mut releases = Vec::new();
        for index in 0..2 {
            let (tx, rx) = mpsc::channel();
            releases.push(tx);
            let entered = entered_tx.clone();
            executor
                .spawn(async move {
                    entered.send(index).unwrap();
                    let _ = rx.recv();
                })
                .detach();
        }
        let (progress_tx, progress_rx) = mpsc::channel();
        let proof = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let a = entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let b = entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_ne!(a, b);
            executor
                .spawn(async move {
                    let _ = progress_tx.send(());
                })
                .detach();
            assert!(progress_rx.try_recv().is_err(), "both workers are held");
        }));
        for release in releases {
            let _ = release.send(());
        }
        let progress = progress_rx.recv_timeout(Duration::from_secs(3));
        drop(executor);
        let mut dispatcher = match Arc::try_unwrap(dispatcher) {
            Ok(dispatcher) => dispatcher,
            Err(_) => panic!("executor retained dispatcher"),
        };
        let handles = std::mem::take(&mut dispatcher._background_threads);
        let count = handles.len();
        drop(dispatcher);
        let joined = handles
            .into_iter()
            .map(|handle| handle.join())
            .collect::<Vec<_>>();
        assert!(joined.iter().all(Result::is_ok));
        println!("two held jobs released; queued progress={progress:?}; joined_threads={count}");
        if let Err(panic) = proof {
            std::panic::resume_unwind(panic);
        }
        assert!(progress.is_ok());
        assert_eq!(count, 3);
    }

    #[test]
    fn calloop_works() {
        let mut event_loop = calloop::EventLoop::try_new().unwrap();
        let handle = event_loop.handle();

        let (tx, rx) = PriorityQueueCalloopReceiver::new();

        struct Data {
            got_msg: bool,
            got_closed: bool,
        }

        let mut data = Data {
            got_msg: false,
            got_closed: false,
        };

        let _channel_token = handle
            .insert_source(rx, move |evt, &mut (), data: &mut Data| match evt {
                Event::Msg(()) => {
                    data.got_msg = true;
                }

                Event::Closed => {
                    data.got_closed = true;
                }
            })
            .unwrap();

        // nothing is sent, nothing is received
        event_loop
            .dispatch(Some(::std::time::Duration::ZERO), &mut data)
            .unwrap();

        assert!(!data.got_msg);
        assert!(!data.got_closed);
        // a message is send

        tx.send(Priority::Medium, ()).unwrap();
        event_loop
            .dispatch(Some(::std::time::Duration::ZERO), &mut data)
            .unwrap();

        assert!(data.got_msg);
        assert!(!data.got_closed);

        // the sender is dropped
        drop(tx);
        event_loop
            .dispatch(Some(::std::time::Duration::ZERO), &mut data)
            .unwrap();

        assert!(data.got_msg);
        assert!(data.got_closed);
    }
}
