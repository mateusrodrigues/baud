//! The client core's client, which hangs up without holding up the app: at
//! the end of a connection it sends what is left and waits for the server,
//! for up to half a second.

use std::cell::RefCell;
use std::ops::Deref;
use std::thread::{self, JoinHandle};

use baud_client_core::client;
use baud_client_core::engine::{EngineConfig, Event};
use baud_client_core::link::Dial;

thread_local! {
    /// The clients still hanging up.
    static HANGING_UP: RefCell<Vec<JoinHandle<()>>> = const { RefCell::new(Vec::new()) };
}

/// There until it is dropped, which returns at once.
pub struct Client(Option<client::Client>);

impl Client {
    pub fn start(
        dialer: impl Dial + 'static,
        config: EngineConfig,
        events: impl FnMut(Event) + Send + 'static,
    ) -> Self {
        Self(Some(client::Client::start(dialer, config, events)))
    }
}

impl Deref for Client {
    type Target = client::Client;

    fn deref(&self) -> &client::Client {
        self.0.as_ref().expect("taken only when dropped")
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let client = self.0.take();
        let thread = thread::spawn(move || drop(client));
        HANGING_UP.with_borrow_mut(|threads| {
            threads.retain(|t| !t.is_finished());
            threads.push(thread);
        });
    }
}

/// Waits for the clients dropped so far, for the end of the app: what they
/// still send would be lost with the process.
pub fn wait_for_hang_ups() {
    for thread in HANGING_UP.take() {
        let _ = thread.join();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use baud_client_core::connection::DialError;
    use baud_client_core::link::Link;

    use super::*;

    /// Dials until it is told to stop, and says when it does.
    struct Stuck {
        dialing: mpsc::SyncSender<()>,
        stop: std::sync::Mutex<mpsc::Receiver<()>>,
    }

    impl Dial for Stuck {
        fn dial(&self) -> Result<Link, DialError> {
            let _ = self.dialing.try_send(());
            let _ = self.stop.lock().unwrap().recv();
            Err(DialError {
                message: "stopped".into(),
                fatal: true,
            })
        }
    }

    #[test]
    fn it_hangs_up_on_a_thread_that_the_app_can_wait_for() {
        let (dialing, dials) = mpsc::sync_channel(1);
        let (stop, stopped) = mpsc::channel();
        let dialer = Stuck {
            dialing,
            stop: std::sync::Mutex::new(stopped),
        };
        let client = Client::start(dialer, EngineConfig::default(), |_| {});
        dials.recv_timeout(Duration::from_secs(10)).unwrap();
        drop(client);
        assert_eq!(HANGING_UP.with_borrow(Vec::len), 1);
        drop(stop);
        wait_for_hang_ups();
        assert_eq!(HANGING_UP.with_borrow(Vec::len), 0);
    }
}
