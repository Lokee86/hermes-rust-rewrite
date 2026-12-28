use super::{ConnectionFailure as Failure, DEADLINE, Identity, wire};
use crate::redial::Dial;
use mercury_gateway_core::messaging::{
    Adapter, AdapterFuture, DeliveryIntent, DeliveryPart, DeliveryResult, Disposition,
    GatewayError, Ingress, PreparationFailure, RetryScope, SendAttempt, VerifiedInstallation,
    runtime::valid_id,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex as StateMutex},
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Dispatch {
    attempt: SendAttempt,
    cancel: CancellationToken,
    reply: oneshot::Sender<DeliveryResult>,
}

struct Pending {
    id: String,
    deadline: Instant,
    reply: oneshot::Sender<DeliveryResult>,
}

/// One socket, reader and reply channel per verified owner generation. There
/// is no process-wide connection map that an old reader can clear on close.
pub(super) struct Session {
    identity: Identity,
    origin: String,
    limits: wire::Limits,
    tx: mpsc::Sender<Dispatch>,
    transport: Mutex<Option<(wire::Socket, mpsc::Receiver<Dispatch>)>>,
    dial: Arc<StateMutex<Dial>>,
    generation: u64,
}

fn retry() -> DeliveryResult {
    DeliveryResult::Retryable {
        after: Duration::from_secs(1),
        scope: RetryScope::Account,
    }
}

fn admission_failure(error: GatewayError) -> Failure {
    match error {
        GatewayError::StaleConnection => Failure::Stopped,
        _ => Failure::Retryable,
    }
}

fn recheck_failure(error: GatewayError) -> DeliveryResult {
    match error {
        GatewayError::Forbidden | GatewayError::Invalid => DeliveryResult::Rejected,
        _ => retry(),
    }
}

fn abandoned(cancel: &CancellationToken, reply: &oneshot::Sender<DeliveryResult>) -> bool {
    cancel.is_cancelled() || reply.is_closed()
}

impl Session {
    pub(super) fn new(
        socket: wire::Socket,
        identity: &Identity,
        origin: String,
        limits: wire::Limits,
        dial: Arc<StateMutex<Dial>>,
        generation: u64,
    ) -> Self {
        let (tx, rx) = mpsc::channel(1);
        Self {
            identity: identity.clone(),
            origin,
            limits,
            tx,
            transport: Mutex::new(Some((socket, rx))),
            dial,
            generation,
        }
    }

    async fn run(&self, ingress: Ingress) -> Result<(), wire::Closed> {
        let (mut socket, mut rx) = self.transport.lock().await.take().ok_or(Failure::Stopped)?;
        let mut pending: Option<Pending> = None;
        loop {
            // An outstanding send has a shorter deadline than a quiet
            // socket. Inbound events must not extend the reply deadline.
            let deadline = pending.as_ref().map(|waiting| waiting.deadline);
            tokio::select! {
                biased;
                _ = async { if let Some(at) = deadline { tokio::time::sleep_until(at).await } },
                    if deadline.is_some() => return Err(Failure::Retryable.into()),
                dispatch = rx.recv(), if pending.is_none() => {
                    pending = self.dispatch(&ingress, &mut socket, dispatch.ok_or(Failure::Stopped)?).await?;
                }
                result = wire::next_ended(&mut socket) => {
                    let frame = result?;
                    match frame["type"].as_str() {
                        Some("inbound") => self.receive(&ingress, &mut socket, &frame).await?,
                        Some("outbound_result") => self.complete(&mut pending, &frame),
                        Some("descriptor") => return Err(Failure::Configuration.into()),
                        _ => {}
                    }
                }
            }
        }
    }

    async fn receive(
        &self,
        ingress: &Ingress,
        socket: &mut wire::Socket,
        frame: &Value,
    ) -> Result<(), wire::Closed> {
        let Some(event) = wire::inbound(frame, &self.identity) else {
            return Ok(());
        };
        let buffer = frame.get("bufferId").filter(|id| !id.is_null());
        if buffer.is_some_and(|id| !id.as_str().is_some_and(valid_id)) {
            return Ok(());
        }
        let result = ingress
            .submit(vec![event], None)
            .await
            .map_err(|error| wire::Closed::from(admission_failure(error)))?;
        // A repeat still has a durable receipt. A conflicting payload with
        // the same ID must not advance the connector's buffer.
        if let (Some(buffer), [receipt]) = (buffer, result.receipts.as_slice())
            && !matches!(
                receipt.disposition,
                Disposition::Invalid | Disposition::Conflict
            )
        {
            wire::write(socket, json!({"type":"inbound_ack", "bufferId":buffer})).await?;
        }
        Ok(())
    }

    async fn dispatch(
        &self,
        ingress: &Ingress,
        socket: &mut wire::Socket,
        dispatch: Dispatch,
    ) -> Result<Option<Pending>, wire::Closed> {
        let Dispatch {
            attempt,
            cancel,
            reply,
        } = dispatch;
        let id = Uuid::new_v4().to_string();
        let Some(frame) = self.limits.outbound(&attempt, &self.identity.bot_id, &id) else {
            let _ = reply.send(DeliveryResult::Rejected);
            return Ok(None);
        };
        if let Err(error) = ingress.recheck_send(&attempt).await {
            let _ = reply.send(recheck_failure(error));
            return Ok(None);
        }
        if abandoned(&cancel, &reply) {
            let _ = reply.send(retry());
            return Ok(None);
        }
        // Beyond this point the peer may have published the message. Dropping
        // the reply sender records an uncertain delivery, never a blind retry.
        wire::write(socket, frame).await?;
        Ok(Some(Pending {
            id,
            reply,
            deadline: Instant::now() + DEADLINE,
        }))
    }

    fn complete(&self, pending: &mut Option<Pending>, frame: &Value) {
        if pending
            .as_ref()
            .is_some_and(|wait| frame["requestId"] == wait.id)
            && wire::matches_identity(frame, &self.identity)
            && wire::matches_identity(&frame["result"], &self.identity)
            && let Some(waiting) = pending.take()
        {
            let _ = waiting.reply.send(wire::delivery(&frame["result"]));
        }
    }
}

impl Adapter for Session {
    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        Some(VerifiedInstallation {
            // Account bindings use installation, tenant and application. A
            // different connector can independently assign all three IDs.
            installation: format!("{}/{}", self.origin, self.identity.gateway_id),
            tenant: Some(self.identity.tenant.clone()),
            application: Some(self.identity.bot_id.clone()),
            receiver: None,
            origin: self
                .origin
                .starts_with("https://")
                .then(|| self.origin.clone()),
            device: None,
            local_client: None,
        })
    }

    fn listen(&self, ingress: Ingress, cancel: CancellationToken) -> AdapterFuture<'_, Failure> {
        Box::pin(async move {
            self.dial
                .lock()
                .expect("relay dial state")
                .listened();
            let ended = tokio::select! {
                biased;
                _ = cancel.cancelled() => wire::Closed::from(Failure::Stopped),
                result = self.run(ingress) => match result {
                    Ok(()) => wire::Closed::from(Failure::Stopped),
                    Err(ended) => ended,
                },
            };
            self.dial.lock().expect("relay dial state").finished(
                self.generation,
                ended.failure,
                ended.close,
                std::time::Instant::now(),
            );
            ended.failure
        })
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        self.limits.prepare(intent)
    }

    fn send(
        &self,
        attempt: SendAttempt,
        _: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, DeliveryResult> {
        Box::pin(self.queue(attempt, cancel))
    }
}

impl Session {
    pub(super) async fn queue(
        &self,
        attempt: SendAttempt,
        cancel: CancellationToken,
    ) -> DeliveryResult {
        let (reply, response) = oneshot::channel();
        let dispatch = Dispatch {
            attempt,
            cancel: cancel.clone(),
            reply,
        };
        if cancel.is_cancelled() || self.tx.try_send(dispatch).is_err() {
            return retry();
        }
        tokio::select! {
            result = response => result.unwrap_or(DeliveryResult::Uncertain),
            _ = cancel.cancelled() => DeliveryResult::Uncertain,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_obsolete_listener_stops_and_denied_sends_do_not_retry() {
        assert_eq!(
            admission_failure(GatewayError::StaleConnection),
            Failure::Stopped
        );
        assert_eq!(
            admission_failure(GatewayError::TemporarilyUnavailable),
            Failure::Retryable
        );
        for error in [GatewayError::Invalid, GatewayError::Forbidden] {
            assert_eq!(recheck_failure(error), DeliveryResult::Rejected);
        }
        assert_eq!(
            recheck_failure(GatewayError::TemporarilyUnavailable),
            retry()
        );
    }

    #[test]
    fn cancellation_or_a_dropped_receiver_stops_a_queued_write() {
        let cancel = CancellationToken::new();
        let (tx, rx) = oneshot::channel();
        assert!(!abandoned(&cancel, &tx));
        cancel.cancel();
        assert!(abandoned(&cancel, &tx));
        drop(rx);
        assert!(abandoned(&CancellationToken::new(), &tx));
    }
}
