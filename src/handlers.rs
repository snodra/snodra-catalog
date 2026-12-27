//! The handlers of the reserved types `snodra.catalog.*`, on the [`Store`].
//!
//! A wrong request (a missing actor, an unknown policy, too many contracts) is refused with a
//! short message. The protocol keeps `INVALID_REQUEST` for the library's own answer to a payload
//! that does not decode: a handler's refusal is always `HANDLER_ERROR`. So the refusal is a
//! `HANDLER_ERROR` whose message is the reason and whose details are [`INVALID_REQUEST_DETAILS`]
//! (`{"code":"INVALID_REQUEST"}`), which the hub maps to its own `INVALID_REQUEST`. A database
//! failure is a `HANDLER_ERROR` with details `{"code":"UNAVAILABLE"}`; its cause is logged, not
//! sent.

use std::future::Future;

use snodra_messaging::{MessageContext, MessagingError, SnodraMessagingBuilder};

use crate::messages::{
    Accept, Audit, Check, Deprecate, History, Lifecycle, Record, Retire, SetPolicy, Undeprecate,
};
use crate::store::{Store, StoreError};

/// The details of a refusal of a wrong request.
pub const INVALID_REQUEST_DETAILS: &[u8] = br#"{"code":"INVALID_REQUEST"}"#;
/// The details of a failure of the database.
pub const UNAVAILABLE_DETAILS: &[u8] = br#"{"code":"UNAVAILABLE"}"#;

/// The longest header value a log line carries.
const MAX_LOGGED: usize = 128;

/// Every reserved type: the queries `Check`, `History`, `Lifecycle`, `Audit` and the commands
/// `Record`, `SetPolicy`, `Deprecate`, `Undeprecate`, `Retire`, `Accept`.
pub const TYPES: [&str; 10] = [
    "snodra.catalog.Check",
    "snodra.catalog.History",
    "snodra.catalog.Lifecycle",
    "snodra.catalog.Audit",
    "snodra.catalog.Record",
    "snodra.catalog.SetPolicy",
    "snodra.catalog.Deprecate",
    "snodra.catalog.Undeprecate",
    "snodra.catalog.Retire",
    "snodra.catalog.Accept",
];

fn clip(s: &str) -> String {
    match s.char_indices().nth(MAX_LOGGED) {
        Some((end, _)) => s[..end].to_string(),
        None => s.to_string(),
    }
}

/// The library's error of a store error (see the module docs).
fn answered<T>(
    kind: &'static str,
    ctx: &MessageContext,
    result: Result<T, StoreError>,
) -> Result<T, MessagingError> {
    let correlation_id = clip(&ctx.correlation_id);
    match result {
        Ok(value) => {
            tracing::debug!(kind, correlation_id, "catalogue call answered");
            Ok(value)
        }
        Err(StoreError::Invalid(message)) => {
            tracing::info!(kind, correlation_id, reason = %clip(&message), "catalogue call refused");
            Err(refusal(ctx, message, INVALID_REQUEST_DETAILS))
        }
        Err(StoreError::Database(message)) => {
            tracing::warn!(kind, correlation_id, error = %message, "catalogue call failed");
            Err(refusal(
                ctx,
                "the catalogue's database failed".into(),
                UNAVAILABLE_DETAILS,
            ))
        }
    }
}

fn refusal(ctx: &MessageContext, message: String, details: &[u8]) -> MessagingError {
    MessagingError::RemoteHandler {
        type_name: ctx.type_name.clone(),
        message,
        details: details.to_vec(),
    }
}

fn run<T, F, Fut>(
    store: &Store,
    kind: &'static str,
    ctx: MessageContext,
    call: F,
) -> impl Future<Output = Result<T, MessagingError>> + use<T, F, Fut>
where
    F: FnOnce(Store) -> Fut,
    Fut: Future<Output = Result<T, StoreError>>,
{
    let fut = call(store.clone());
    async move { answered(kind, &ctx, fut.await) }
}

/// `builder` with a handler for every reserved type ([`TYPES`]), each on `store`.
pub fn handlers(builder: SnodraMessagingBuilder, store: Store) -> SnodraMessagingBuilder {
    let (check, history, lifecycle, audit) =
        (store.clone(), store.clone(), store.clone(), store.clone());
    let (record, policy, deprecate, undeprecate, retire, accept) = (
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        store,
    );
    builder
        .query_handler::<Check, _, _>(move |request, ctx| {
            run(&check, "check", ctx, |s| async move {
                s.answer_check(request).await
            })
        })
        .query_handler::<History, _, _>(move |request, ctx| {
            run(&history, "history", ctx, |s| async move {
                s.history(request).await
            })
        })
        .query_handler::<Lifecycle, _, _>(move |_request, ctx| {
            run(&lifecycle, "lifecycle", ctx, |s| async move {
                s.lifecycle().await
            })
        })
        .query_handler::<Audit, _, _>(move |request, ctx| {
            run(
                &audit,
                "audit",
                ctx,
                |s| async move { s.audit(request).await },
            )
        })
        .command_handler::<Record, _, _>(move |request, ctx| {
            run(&record, "record", ctx, |s| async move {
                s.record(request).await
            })
        })
        .command_handler::<SetPolicy, _, _>(move |request, ctx| {
            run(&policy, "set-policy", ctx, |s| async move {
                s.set_policy(request).await
            })
        })
        .command_handler::<Deprecate, _, _>(move |request, ctx| {
            run(&deprecate, "deprecate", ctx, |s| async move {
                s.deprecate(request).await
            })
        })
        .command_handler::<Undeprecate, _, _>(move |request, ctx| {
            run(&undeprecate, "undeprecate", ctx, |s| async move {
                s.undeprecate(request).await
            })
        })
        .command_handler::<Retire, _, _>(move |request, ctx| {
            run(&retire, "retire", ctx, |s| async move {
                s.retire(request).await
            })
        })
        .command_handler::<Accept, _, _>(move |request, ctx| {
            run(&accept, "accept", ctx, |s| async move {
                s.accept(request).await
            })
        })
}
