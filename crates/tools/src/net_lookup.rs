//! Name lookups. The system's resolver cannot be interrupted: a lookup whose call is over goes on, with
//! its thread and its socket, until the resolver gives up. So only a few can be open at a time, and
//! calls that ask for the same name share one.

use std::collections::BTreeMap;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use ader_hooks::{Violation, ViolationKind};

use crate::net::{NetError, STOP_POLL};

/// Lookups that can be open at a time, each from its start until the resolver returns.
const MAX_OPEN: usize = 16;

#[derive(Debug)]
pub struct Lookups {
    resolver: fn(&str, u16) -> io::Result<Vec<SocketAddr>>,
    open: Mutex<BTreeMap<(String, u16), Arc<Lookup>>>,
}

#[derive(Debug, Default)]
struct Lookup {
    /// Set once the resolver returned.
    answer: Mutex<Option<Result<Vec<SocketAddr>, String>>>,
    answered: Condvar,
}

pub static OF_THIS_PROCESS: Lookups =
    Lookups::new(|name, port| Ok((name, port).to_socket_addrs()?.collect()));

impl Lookups {
    pub const fn new(resolver: fn(&str, u16) -> io::Result<Vec<SocketAddr>>) -> Self {
        Self { resolver, open: Mutex::new(BTreeMap::new()) }
    }

    /// The addresses of `name`, waited for until `stopped` says so. A refusal at once when too many
    /// lookups are open.
    pub fn ask(
        &'static self,
        name: &str,
        port: u16,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Vec<SocketAddr>, NetError> {
        let lookup = self.join_or_start(name, port)?;
        let mut answer = lock(&lookup.answer);
        loop {
            if let Some(answer) = &*answer {
                return answer
                    .clone()
                    .map_err(|why| NetError::Failed(format!("cannot resolve `{name}`: {why}")));
            }
            if stopped() {
                return Err(NetError::Stopped);
            }
            answer =
                lookup.answered.wait_timeout(answer, STOP_POLL).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    fn join_or_start(&'static self, name: &str, port: u16) -> Result<Arc<Lookup>, NetError> {
        let key = (name.to_owned(), port);
        // Held until the lookup is entered, so that it cannot end before.
        let mut open = lock(&self.open);
        if let Some(lookup) = open.get(&key) {
            return Ok(Arc::clone(lookup));
        }
        if open.len() >= MAX_OPEN {
            return Err(NetError::Refused(too_many(name)));
        }
        let lookup = Arc::new(Lookup::default());
        let (started, asked) = (Arc::clone(&lookup), key.clone());
        thread::Builder::new()
            .name("ader-lookup".into())
            .spawn(move || {
                let answer = (self.resolver)(&asked.0, asked.1).map_err(|e| e.to_string());
                lock(&self.open).remove(&asked);
                *lock(&started.answer) = Some(answer);
                started.answered.notify_all();
            })
            .map_err(|e| NetError::Failed(format!("cannot start a network thread: {e}")))?;
        open.insert(key, Arc::clone(&lookup));
        Ok(lookup)
    }
}

fn too_many(name: &str) -> Violation {
    Violation {
        kind: ViolationKind::Budget,
        rule: "net.lookups".into(),
        limit: Some(MAX_OPEN as u64),
        used: Some(MAX_OPEN as u64),
        message: format!("`{name}` was not looked up: {MAX_OPEN} name lookups are open without an answer"),
        hint: "Each ends when the system's resolver answers or gives up, which can take half a minute. Try again \
               then; if it stays like this, the machine's DNS does not work."
            .into(),
    }
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::*;

    /// As many lookups as may be open, none of them answered before `resolver` returns. Their calls are over.
    pub fn all_in_use(resolver: fn(&str, u16) -> io::Result<Vec<SocketAddr>>) -> &'static Lookups {
        let lookups: &'static Lookups = Box::leak(Box::new(Lookups::new(resolver)));
        for n in 0..MAX_OPEN {
            let gone = lookups.ask(&format!("silent-{n}.example.com"), 443, &|| true);
            assert!(matches!(gone, Err(NetError::Stopped)), "{n}: {gone:?}");
        }
        lookups
    }

    #[test]
    fn a_lookup_without_an_answer_keeps_its_place_until_the_resolver_gives_up() {
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        static GIVES_UP: AtomicBool = AtomicBool::new(false);
        fn silent(_: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
            ASKED.fetch_add(1, Ordering::SeqCst);
            while !GIVES_UP.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(vec![SocketAddr::from(([192, 0, 2, 1], port))])
        }
        let lookups = all_in_use(silent);
        let started = Instant::now();
        let too_late = || started.elapsed() > Duration::from_secs(5);
        // A lookup is open before its thread has come to the resolver.
        while ASKED.load(Ordering::SeqCst) < MAX_OPEN {
            assert!(!too_late(), "only {ASKED:?} lookups came to the resolver");
            thread::sleep(Duration::from_millis(1));
        }
        let asked = Instant::now();
        match lookups.ask("one-more.example.com", 443, &too_late) {
            Err(NetError::Refused(v)) => {
                let e = ader_engine::HostError::from(v);
                assert_eq!((&e.fields["kind"], &e.fields["limit"]), (&json!("budget"), &json!(16)), "{e:?}");
            }
            other => panic!("not refused: {other:?}"),
        }
        assert!(asked.elapsed() < Duration::from_secs(1), "not at once: {:?}", asked.elapsed());

        GIVES_UP.store(true, Ordering::SeqCst);
        let free = loop {
            match lookups.ask("one-more.example.com", 443, &too_late) {
                Err(NetError::Refused(_)) if !too_late() => thread::sleep(Duration::from_millis(5)),
                other => break other,
            }
        };
        assert_eq!(free.unwrap(), [SocketAddr::from(([192, 0, 2, 1], 443))]);
        assert_eq!(ASKED.load(Ordering::SeqCst), 17, "the refused call asked the resolver");
    }

    /// A program may open many connections to one host at once: that is one lookup, not one each.
    #[test]
    fn calls_for_the_same_name_share_a_lookup() {
        const CALLS: usize = 40;
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        static WAITING: AtomicUsize = AtomicUsize::new(0);
        fn slow(_: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
            ASKED.fetch_add(1, Ordering::SeqCst);
            let started = Instant::now();
            while WAITING.load(Ordering::SeqCst) < CALLS && started.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(vec![SocketAddr::from(([192, 0, 2, 1], port))])
        }
        static LOOKUPS: Lookups = Lookups::new(slow);
        let calls: Vec<_> = (0..CALLS)
            .map(|_| {
                thread::spawn(|| {
                    let waits = AtomicBool::new(false);
                    LOOKUPS.ask("registry.example.com", 443, &|| {
                        if !waits.swap(true, Ordering::SeqCst) {
                            WAITING.fetch_add(1, Ordering::SeqCst);
                        }
                        false
                    })
                })
            })
            .collect();
        for call in calls {
            assert_eq!(call.join().unwrap().unwrap(), [SocketAddr::from(([192, 0, 2, 1], 443))]);
        }
        assert_eq!(ASKED.load(Ordering::SeqCst), 1);
    }
}
