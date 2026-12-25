use std::sync::Arc;

use operit_host_api::HostManager::defaultHostRuntimeTaskSchedulerHost;
use operit_host_api::{HostRuntimeTaskSchedulerHost, ManagedRuntimeProcess};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

const REQUEST_TIMEOUT_MS: u64 = 120_000;
const EVENT_IDLE_MS: u64 = 210_000;
const POLL_MS: u64 = 20;
const EVENT_CAPACITY: usize = 1024;
const CLOSED: &str = "Codex app-server transport closed";

type Reply = oneshot::Sender<Result<Value, String>>;

struct Write {
    packet: Value,
    reply: Option<Reply>,
}

pub(super) struct Client {
    scheduler: Arc<dyn HostRuntimeTaskSchedulerHost>,
    writes: mpsc::Sender<Write>,
    events: mpsc::Receiver<Result<Value, String>>,
    shutdown: Option<oneshot::Sender<Option<Value>>>,
    active_turn: Option<(String, String)>,
    last_id: u64,
    initialized: bool,
}

impl Client {
    pub(super) fn new(process: Box<dyn ManagedRuntimeProcess>) -> Self {
        Self::with_scheduler(process, defaultHostRuntimeTaskSchedulerHost())
    }

    fn with_scheduler(
        process: Box<dyn ManagedRuntimeProcess>,
        scheduler: Arc<dyn HostRuntimeTaskSchedulerHost>,
    ) -> Self {
        let (writes, input) = mpsc::channel(64);
        let (output, events) = mpsc::channel(EVENT_CAPACITY + 1);
        let (shutdown, stop) = oneshot::channel();
        let worker = Worker {
            process,
            scheduler: scheduler.clone(),
            input,
            output,
            pending: None,
        };
        let scheduled = scheduler.scheduleHostRuntimeBlockingAsyncTask(
            "codex-stdio",
            Box::new(move || Box::pin(worker.run(stop))),
        );
        Self {
            scheduler,
            writes,
            events,
            shutdown: scheduled.ok().map(|_| shutdown),
            active_turn: None,
            last_id: 0,
            initialized: false,
        }
    }

    pub(super) async fn initialize(&mut self) -> Result<(), String> {
        if self.initialized {
            return Ok(());
        }
        self.request(
            "initialize",
            json!({
                "clientInfo": {"name": "operit", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true}
            }),
        )
        .await?;
        self.exchange(json!({"method": "initialized", "params": {}}))
            .await?;
        self.initialized = true;
        Ok(())
    }

    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.last_id += 1;
        let mut packet = json!({"id": self.last_id, "method": method});
        packet["params"] = params;
        self.exchange(packet).await
    }

    async fn exchange(&mut self, packet: Value) -> Result<Value, String> {
        let (reply, response) = oneshot::channel();
        self.enqueue(packet, Some(reply))?;
        tokio::select! {
            biased;
            result = response => result.map_err(|_| CLOSED.to_owned())?,
            elapsed = self.scheduler.waitForHostRuntimeDelay(REQUEST_TIMEOUT_MS) => {
                self.close();
                elapsed.map_err(|_| "Codex request timer failed")?;
                Err("Codex app-server request timed out after 120s".into())
            }
        }
    }

    pub(super) async fn next(&mut self) -> Result<Value, String> {
        // A closed pipe and an idle process both return None while the child is still alive.
        tokio::select! {
            biased;
            packet = self.events.recv() => packet.unwrap_or_else(|| Err(CLOSED.into())),
            elapsed = self.scheduler.waitForHostRuntimeDelay(EVENT_IDLE_MS) => {
                self.close();
                elapsed.map_err(|_| "Codex event timer failed")?;
                Err("Codex app-server event stream idle for 210s".into())
            }
        }
    }

    pub(super) fn respond(&mut self, id: Value, result: Value) -> Result<(), String> {
        let mut packet = json!({"id": id});
        packet["result"] = result;
        self.enqueue(packet, None)
    }

    pub(super) fn reject(&mut self, id: Value, reason: &str) -> Result<(), String> {
        self.enqueue(
            json!({"id": id, "error": {"code": -32000, "message": reason}}),
            None,
        )
    }

    fn enqueue(&self, packet: Value, reply: Option<Reply>) -> Result<(), String> {
        if self.shutdown.is_none() {
            return Err(CLOSED.into());
        }
        self.writes
            .try_send(Write { packet, reply })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Closed(_) => CLOSED.into(),
                mpsc::error::TrySendError::Full(_) => "Codex stdin queue full".into(),
            })
    }

    pub(super) fn set_active_turn(&mut self, thread: &str, turn: &str) {
        self.active_turn = Some((thread.to_owned(), turn.to_owned()));
    }

    pub(super) fn finish_turn(&mut self) {
        self.active_turn = None;
    }

    fn close(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let interrupt = self.active_turn.take().map(|(thread, turn)| {
                json!({
                    "id": self.last_id + 1,
                    "method": "turn/interrupt",
                    "params": {"threadId": thread, "turnId": turn}
                })
            });
            let _ = shutdown.send(interrupt);
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

// One blocking Host task owns the Send-only process, including all writes and teardown.
struct Worker {
    process: Box<dyn ManagedRuntimeProcess>,
    scheduler: Arc<dyn HostRuntimeTaskSchedulerHost>,
    input: mpsc::Receiver<Write>,
    output: mpsc::Sender<Result<Value, String>>,
    pending: Option<(u64, Reply)>,
}

impl Worker {
    async fn run(mut self, mut stop: oneshot::Receiver<Option<Value>>) {
        let (interrupt, error) = tokio::select! {
            biased;
            signal = &mut stop => (signal.ok().flatten(), None),
            result = self.pump() => (stop.try_recv().ok().flatten(), result.err()),
        };
        self.input.close();
        if let Some(error) = error {
            if let Some((_, reply)) = self.pending.take() {
                let _ = reply.send(Err(error.into()));
            }
            let _ = self.output.try_send(Err(error.into()));
        }
        if let Some(packet) = interrupt {
            if self.process.writeLine(&packet.to_string()).is_ok() {
                let _ = self.process.readStdoutLine(100);
            }
        }
        let _ = self.process.kill();
    }

    async fn pump(&mut self) -> Result<(), &'static str> {
        loop {
            self.process
                .drainStderr()
                .map_err(|_| "Codex stderr read failed")?;
            for _ in 0..64 {
                match self.input.try_recv() {
                    Ok(write) => self.write(write)?,
                    Err(mpsc::error::TryRecvError::Disconnected) => return Ok(()),
                    Err(mpsc::error::TryRecvError::Empty) => {}
                }
                if let Some(line) = self.read()? {
                    self.route(&line)?;
                    continue;
                }
                tokio::select! {
                    write = self.input.recv() => self.write(write.ok_or(CLOSED)?)?,
                    delay = self.scheduler.waitForHostRuntimeDelay(POLL_MS) => {
                        delay.map_err(|_| "Codex stdout poll timer failed")?;
                    }
                }
                break;
            }
            tokio::task::yield_now().await;
        }
    }

    fn read(&self) -> Result<Option<String>, &'static str> {
        let read = || {
            self.process
                .readStdoutLine(0)
                .map_err(|_| "Codex stdout read failed")
        };
        if let Some(line) = read()? {
            return Ok(Some(line));
        }
        if self
            .process
            .isRunning()
            .map_err(|_| "Codex process status failed")?
        {
            return Ok(None);
        }
        // Native isRunning joins the pipe readers on exit; a final frame may now be buffered.
        read()?.map(Some).ok_or("Codex app-server stdout closed")
    }

    fn write(&mut self, write: Write) -> Result<(), &'static str> {
        if write.reply.as_ref().is_some_and(Reply::is_closed) {
            return Ok(());
        }
        if self.process.writeLine(&write.packet.to_string()).is_err() {
            if let Some(reply) = write.reply {
                let _ = reply.send(Err("Codex stdin write failed".into()));
            }
            return Err("Codex stdin write failed");
        }
        if let Some(reply) = write.reply {
            if let Some(id) = write.packet["id"].as_u64() {
                // &mut Client permits just one waiter. A cancelled waiter's late reply is stale.
                self.pending = Some((id, reply));
            } else {
                let _ = reply.send(Ok(Value::Null));
            }
        }
        Ok(())
    }

    fn route(&mut self, line: &str) -> Result<(), &'static str> {
        let Ok(mut packet) = serde_json::from_str::<Value>(line) else {
            return Ok(());
        };
        if packet["method"].is_string() {
            // Reserve one slot for the terminal error; never wait for next() inside a request.
            if self.output.capacity() <= 1 {
                return Err("Codex event queue full");
            }
            return self.output.try_send(Ok(packet)).map_err(|_| CLOSED);
        }
        let id = packet["id"]
            .as_u64()
            .or_else(|| packet["id"].as_str()?.parse().ok());
        if id.is_none() || id != self.pending.as_ref().map(|(id, _)| *id) {
            return Ok(());
        }
        if let Some((_, reply)) = self.pending.take() {
            let result = if !packet["error"].is_null() {
                match packet["error"]["code"].as_i64() {
                    Some(code) => Err(format!("Codex RPC error ({code})")),
                    None => Err("Codex RPC error".into()),
                }
            } else {
                packet
                    .get_mut("result")
                    .map(Value::take)
                    .ok_or_else(|| "Invalid Codex RPC response".into())
            };
            let _ = reply.send(result);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use operit_host_api::{HostResult, HostRuntimeAsyncTask, HostRuntimeTask, HostRuntimeTurnFuture};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Scheduler(Mutex<Option<HostRuntimeAsyncTask>>);

    impl HostRuntimeTaskSchedulerHost for Scheduler {
        fn monotonicTimeMillis(&self) -> HostResult<u64> {
            Ok(0)
        }

        fn scheduleHostRuntimeTask(&self, _: &str, _: HostRuntimeTask) -> HostResult<()> {
            unreachable!()
        }

        fn scheduleHostRuntimeAsyncTask(
            &self,
            _: &str,
            task: HostRuntimeAsyncTask,
        ) -> HostResult<()> {
            *self.0.lock().unwrap() = Some(task);
            Ok(())
        }

        fn scheduleHostRuntimeCooperativeAsyncTask(
            &self,
            _: &str,
            _: HostRuntimeAsyncTask,
        ) -> HostResult<()> {
            unreachable!()
        }

        fn scheduleDelayedHostRuntimeTask(
            &self,
            _: &str,
            _: u64,
            _: HostRuntimeTask,
        ) -> HostResult<()> {
            unreachable!()
        }

        fn waitForHostRuntimeDelay(&self, ms: u64) -> HostRuntimeTurnFuture {
            Box::pin(async move {
                let ticks = if ms == POLL_MS { 1 } else { 32 };
                for _ in 0..ticks {
                    tokio::task::yield_now().await;
                }
                Ok(())
            })
        }
    }

    #[derive(Default)]
    struct Trace {
        writes: Vec<Value>,
        drains: usize,
        killed: bool,
    }

    #[derive(Default)]
    struct Process {
        trace: Arc<Mutex<Trace>>,
        stdout: RefCell<VecDeque<String>>,
        exiting: Cell<bool>,
        final_frame: Cell<bool>,
    }

    impl ManagedRuntimeProcess for Process {
        fn writeLine(&self, line: &str) -> HostResult<()> {
            let packet: Value = serde_json::from_str(line).unwrap();
            assert!(!line.contains('\n'));
            assert!(packet.get("jsonrpc").is_none());
            let mut lines = self.stdout.borrow_mut();
            match packet["method"].as_str() {
                Some("initialize") => {
                    lines.push_back("unstructured stderr".into());
                    lines.push_back(json!({"method":"notice", "params":{"n":1}}).to_string());
                    lines.push_back(json!({"id":1, "method":"approval", "params":{}}).to_string());
                    lines.push_back(json!({"id":"tool", "method":"item/tool/call"}).to_string());
                    lines.push_back(json!({"id":1, "result":{}}).to_string());
                }
                Some("query") => {
                    lines.push_back(json!({"id":1, "result":"stale"}).to_string());
                    lines.push_back(json!({"id":"2", "result":[1,2]}).to_string());
                }
                Some("fail") => lines.push_back(
                    json!({
                        "id": packet["id"],
                        "error": {"code": -32602, "message": "private body", "data": "private key"}
                    })
                    .to_string(),
                ),
                Some("exit") => self.exiting.set(true),
                _ => {}
            }
            self.trace.lock().unwrap().writes.push(packet);
            Ok(())
        }

        fn writeLines(&self, _: &[String]) -> HostResult<()> {
            unreachable!()
        }

        fn readStdoutLine(&self, _: u64) -> HostResult<Option<String>> {
            Ok(self.stdout.borrow_mut().pop_front())
        }

        fn drainStderr(&self) -> HostResult<String> {
            self.trace.lock().unwrap().drains += 1;
            Ok("private stderr".into())
        }

        fn isRunning(&self) -> HostResult<bool> {
            if self.exiting.get() && !self.final_frame.replace(true) {
                self.stdout
                    .borrow_mut()
                    .push_back(json!({"id": 1, "result": null}).to_string());
            }
            Ok(!self.exiting.get())
        }

        fn kill(&self) -> HostResult<()> {
            self.trace.lock().unwrap().killed = true;
            Ok(())
        }
    }

    async fn exercise<F: std::future::Future<Output = ()> + Send>(
        test: impl FnOnce(Client) -> F,
    ) -> Trace {
        let scheduler = Arc::new(Scheduler::default());
        let process = Process::default();
        let trace = process.trace.clone();
        let client = Client::with_scheduler(Box::new(process), scheduler.clone());
        let worker = scheduler.0.lock().unwrap().take().unwrap();
        tokio::join!(worker(), test(client));
        let trace = Arc::into_inner(trace).unwrap().into_inner().unwrap();
        assert!(trace.killed);
        trace
    }

    #[tokio::test]
    async fn handshake_routes_colliding_ids_and_preserves_wire_types() {
        let trace = exercise(|mut client| async move {
            client.initialize().await.unwrap();
            client.initialize().await.unwrap();
            assert_eq!(
                client.next().await.unwrap(),
                json!({"method": "notice", "params": {"n": 1}})
            );
            let approval = client.next().await.unwrap();
            assert_eq!(approval["method"], "approval");
            client
                .respond(approval["id"].clone(), json!({"decision": "accept"}))
                .unwrap();
            let tool = client.next().await.unwrap();
            client.reject(tool["id"].clone(), "unsupported").unwrap();
            assert_eq!(client.request("query", json!({})).await.unwrap(), json!([1,2]));
            client.set_active_turn("thread", "turn");
            client.finish_turn();
        })
        .await;
        assert!(trace.drains > 0);
        assert_eq!(trace.writes.len(), 5);
        assert_eq!(trace.writes[0]["params"]["capabilities"]["experimentalApi"], true);
        assert_eq!(trace.writes[1], json!({"method":"initialized", "params":{}}));
        assert_eq!(trace.writes[2], json!({"id":1,"result":{"decision":"accept"}}));
        assert_eq!(trace.writes[3]["id"], "tool");
        assert_eq!(trace.writes[3]["error"]["message"], "unsupported");
    }

    #[tokio::test]
    async fn cancelled_request_does_not_consume_the_next_reply() {
        exercise(|mut client| async move {
            tokio::select! {
                biased;
                _ = client.request("hang", Value::Null) => panic!("unexpected reply"),
                _ = tokio::task::yield_now() => {}
            }
            let result = client.request("query", Value::Null).await.unwrap();
            assert_eq!(result, json!([1, 2]));
        })
        .await;
    }

    #[tokio::test]
    async fn drop_interrupts_only_the_active_turn() {
        let trace = exercise(|mut client| async move {
            client.set_active_turn("thread", "turn");
            let error = client.request("fail", json!({})).await.unwrap_err();
            assert_eq!(error, "Codex RPC error (-32602)");
        })
        .await;
        assert_eq!(
            trace.writes[1],
            json!({"id": 2, "method": "turn/interrupt", "params": {"threadId": "thread", "turnId": "turn"}})
        );
    }

    #[tokio::test]
    async fn exit_drains_final_result_before_eof() {
        exercise(|mut client| async move {
            assert_eq!(client.request("exit", json!({})).await.unwrap(), Value::Null);
            assert_eq!(client.next().await.unwrap_err(), "Codex app-server stdout closed");
        })
        .await;
    }

    #[tokio::test]
    async fn timeout_closes_transport_without_disclosing_input() {
        exercise(|mut client| async move {
            let error = client
                .request("hang", json!({"key": "private"}))
                .await
                .unwrap_err();
            assert_eq!(error, "Codex app-server request timed out after 120s");
            assert_eq!(client.respond(json!(1), Value::Null).unwrap_err(), CLOSED);
        })
        .await;
    }
}
