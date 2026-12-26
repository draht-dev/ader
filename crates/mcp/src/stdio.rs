//! A server that is a program: one JSON message per line on its stdin and stdout.

use std::time::{Duration, Instant};

use ader_engine::CallContext;
use ader_tools::{Launcher, Service, ServiceError, ServiceProgram};
use serde_json::{json, Map, Value};

use crate::rpc::{
    discovered, initialize_params, initialized, message, parse, Era, Fail, Greeting, Incoming, Limit, Reply,
};

/// How long a server gets to answer `server/discover`. One that says nothing is spoken to in the
/// older protocol; an answer that comes late still counts.
const DISCOVER_WAIT: Duration = Duration::from_secs(5);

/// A running server that has been greeted.
pub(crate) struct Stdio {
    service: Service,
    era: Era,
    pub greeting: Greeting,
    last_id: u64,
}

impl Stdio {
    /// Starts the server and settles the protocol. `legacy`: it is known to need `initialize`.
    pub fn open(
        program: &ServiceProgram,
        launcher: &Launcher,
        legacy: bool,
        limit: Limit,
    ) -> Result<Self, Fail> {
        let ended = match Self::start(program, launcher, legacy, limit) {
            // Some old servers end at a request that is not `initialize`. One that never ran is none of them.
            Err(Fail::Gone(why)) if !legacy => why,
            other => return other,
        };
        let refused = match Self::start(program, launcher, true, limit) {
            Err(Fail::Host(error)) => error.message,
            Err(Fail::NotStarted(why)) => why,
            other => return other,
        };
        // It did not run again, so what the first one wrote is all there is to say why.
        Err(Fail::Gone(format!("{ended}; a second start, for the older protocol, was refused: {refused}")))
    }

    fn start(
        program: &ServiceProgram,
        launcher: &Launcher,
        legacy: bool,
        limit: Limit,
    ) -> Result<Self, Fail> {
        limit.check()?;
        let service = launcher.start(program, limit.ctx).map_err(Fail::Host)?;
        let mut server = Self { service, era: Era::Modern, greeting: Greeting::default(), last_id: 0 };
        let mut probe = None;
        if !legacy {
            let id = server.write("server/discover", Map::new(), limit)?;
            match server.read(&[id], limit.at_most(Instant::now() + DISCOVER_WAIT)) {
                Ok((_, reply)) => {
                    if let Some(greeting) = discovered(reply)? {
                        server.greeting = greeting;
                        return Ok(server);
                    }
                }
                Err(Fail::Deadline) => {
                    limit.check()?;
                    probe = Some(id);
                }
                Err(e) => return Err(e),
            }
        }
        server.era = Era::Opening;
        let id = server.write("initialize", initialize_params(), limit)?;
        let mut wanted = vec![id];
        wanted.extend(probe);
        let reply = loop {
            match server.read(&wanted, limit)? {
                (got, reply) if Some(got) == probe => {
                    if let Some(greeting) = discovered(reply)? {
                        server.era = Era::Modern;
                        server.greeting = greeting;
                        return Ok(server);
                    }
                }
                (_, reply) => break reply,
            }
        };
        (server.era, server.greeting) = initialized(reply)?;
        let done = message(&server.era, None, "notifications/initialized", Map::new())?;
        server.send(&done, limit)?;
        Ok(server)
    }

    /// Whether the server had to be greeted with `initialize`.
    pub fn is_legacy(&self) -> bool {
        self.era != Era::Modern
    }

    /// See [`Service::is_confined`].
    pub fn is_confined(&self) -> bool {
        self.service.is_confined()
    }

    /// The server, unless it has ended or may see old files.
    pub fn if_usable(mut self) -> Option<Self> {
        (!self.service.outdated() && self.service.is_running()).then_some(self)
    }

    /// See [`Service::settle`].
    pub fn settle(self, ctx: &CallContext<'_>) -> Result<Option<Self>, Fail> {
        let Self { service, era, greeting, last_id } = self;
        let service = service.settle(ctx).map_err(Fail::Host)?;
        Ok(service.map(|service| Self { service, era, greeting, last_id }))
    }

    pub fn request(&mut self, method: &str, params: Map<String, Value>, limit: Limit) -> Result<Reply, Fail> {
        let id = self.write(method, params, limit)?;
        self.read(&[id], limit).map(|(_, reply)| reply)
    }

    fn write(&mut self, method: &str, params: Map<String, Value>, limit: Limit) -> Result<u64, Fail> {
        self.last_id += 1;
        let request = message(&self.era, Some(self.last_id), method, params)?;
        self.send(&request, limit)?;
        Ok(self.last_id)
    }

    fn send(&mut self, line: &[u8], limit: Limit) -> Result<(), Fail> {
        self.service.send(line, limit.until, limit.ctx).map_err(fail)
    }

    /// Reads until one of the requests `wanted` is answered.
    fn read(&mut self, wanted: &[u64], limit: Limit) -> Result<(u64, Reply), Fail> {
        loop {
            let line = self.service.receive(limit.until, limit.ctx).map_err(fail)?;
            // Programs print banners and warnings to stdout although they should not: a line that is no
            // message is passed over.
            for incoming in parse(&line).unwrap_or_default() {
                match incoming {
                    Incoming::Reply(Some(id), reply) if wanted.contains(&id) => return Ok((id, reply)),
                    // One request is open, so an error without an id is about that one.
                    Incoming::Reply(None, reply) => return Ok((wanted[0], reply)),
                    // The answer to a request that was given up.
                    Incoming::Reply(..) | Incoming::Notification => {}
                    Incoming::Request(id, method) => self.answer(&id, &method, limit)?,
                }
            }
        }
    }

    /// The older protocol lets a server ask too. ader offers it nothing, but a ping must be answered.
    fn answer(&mut self, id: &Value, method: &str, limit: Limit) -> Result<(), Fail> {
        if self.era == Era::Modern {
            return Ok(());
        }
        let reply = if method == "ping" {
            json!({"jsonrpc": "2.0", "id": id, "result": {}})
        } else {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "not supported by ader"}})
        };
        self.send(reply.to_string().as_bytes(), limit)
    }
}

fn fail(error: ServiceError) -> Fail {
    match error {
        ServiceError::Cancelled => Fail::Cancelled,
        ServiceError::Deadline => Fail::Deadline,
        ServiceError::NotStarted(why) => Fail::NotStarted(why),
        ServiceError::Ended(why) => Fail::Gone(why),
        ServiceError::TooLong => Fail::protocol("it wrote a message that is too long"),
    }
}
