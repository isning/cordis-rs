wit_bindgen::generate!({
    path: "../../wit",
    world: "plugin-with-event-registration",
});

mod generated_echo;
mod generated_lookup_event;

use cordis::plugin::context::Context;
use cordis::plugin::types::{
    EventDeclaration, EventListenerKind, PluginDescriptor, PortableContract,
    ServiceDeclaration, ValueNode, ValuePacket,
};
use exports::cordis::plugin::guest_plugin::{
    CloseReason, Guest, GuestError, GuestPluginInstance, PluginInstance,
};
use std::cell::RefCell;
use std::cell::Cell;

struct Component;

type MatrixCallbackEntry = generated_echo::CallbackLedgerEntry;

fn callback_entry_receipt(entry: &MatrixCallbackEntry) -> String {
    format!(
        "callback-entry|{}|{}|{}|{}",
        entry.source_identity, entry.endpoint_role, entry.invocation_identity, entry.ordinal
    )
}

struct Instance {
    context: Context,
    command: Option<String>,
    matrix_source_identity: String,
    matrix_callback_entries: RefCell<Vec<MatrixCallbackEntry>>,
    portable: RefCell<Option<cordis::plugin::portable_service::ServiceReference>>,
    capability_owner: RefCell<Option<cordis::plugin::portable_capability::CapabilityOwner>>,
    capability_service: RefCell<Option<cordis::plugin::portable_service::ServiceReference>>,
    capability_service_secondary: RefCell<Option<cordis::plugin::portable_service::ServiceReference>>,
    capability_borrow_owner: RefCell<Option<cordis::plugin::portable_capability::CapabilityOwner>>,
    capability_reference: RefCell<Option<cordis::plugin::portable_capability::CapabilityReference>>,
    capability_operation: RefCell<Option<cordis::plugin::portable_capability::CapabilityOperation>>,
    matrix_callback_receipt: RefCell<Option<String>>,
    capability_restart_probe: Cell<u8>,
    capability_sender: RefCell<Option<cordis::plugin::portable_capability::CapabilityStreamSender>>,
    capability_receiver: RefCell<Option<cordis::plugin::portable_capability::CapabilityStreamReceiver>>,
    capability_receiver_secondary: RefCell<Option<cordis::plugin::portable_capability::CapabilityStreamReceiver>>,
    stream_credit_granted: Cell<u32>,
    event_registration: RefCell<Option<generated_lookup_event::lookup::ListenerRegistration>>,
}

fn contract(interface_name: &str) -> PortableContract {
    PortableContract {
        namespace: "cordis.fixture".into(),
        package_name: "lifecycle".into(),
        interface_name: interface_name.into(),
        exact_version: "1.0.0".into(),
        schema_sha256: "4f6f92944c1cb61edca34bfdd74e7d30a6690decd44532c95a0ebc04355f1ca2".into(),
    }
}

fn stream_service_contract() -> cordis::plugin::portable_service::Contract {
    cordis::plugin::portable_service::Contract {
        namespace: "cordis.fixture".into(),
        package_name: "stream-carrier".into(),
        interface_name: "call".into(),
        exact_version: "1.0.0".into(),
        schema_sha256: vec![71; 32],
    }
}

const STREAM_SOURCE_SERVICE: &str = "cordis.fixture.stream-source";
const STREAM_DESTINATION_SERVICE: &str = "cordis.fixture.stream-destination-flow";
const STREAM_DESTINATION_QUERY_SERVICE: &str = "cordis.fixture.stream-destination-query";

fn portable_event_callback_error(
    error: cordis::plugin::portable_event::Error,
) -> GuestError {
    match error {
        cordis::plugin::portable_event::Error::CodecFailure(failure) => GuestError {
            code: failure.code,
            message: failure.message,
        },
        cordis::plugin::portable_event::Error::StaleGeneration(message) => GuestError {
            code: "portable-event/stale-generation".into(),
            message,
        },
        other => GuestError {
            code: "portable-event/provider-adapter".into(),
            message: format!("{other:?}"),
        },
    }
}

impl GuestPluginInstance for Instance {
    fn invoke(&self, callback: u32, call: ValuePacket) -> Result<ValuePacket, GuestError> {
        if callback == 8
            && self.command.as_deref()
                == Some("portable-capability-matrix-stream-controller")
        {
            let mut receiver = self.capability_receiver.borrow_mut();
            let receiver = receiver.as_mut().ok_or_else(|| GuestError {
                code: "capability/matrix-stream-missing-receiver".into(),
                message: "generated stream controller has not been initialized".into(),
            })?;
            let (command, suffix) = generated_echo::decode_request(call).map_err(|message| GuestError {
                code: "capability/matrix-stream-control-request".into(),
                message,
            })?;
            // The shutdown scenario leaves both halves waiting at zero credit.
            if command != "receive-without-grant" {
                receiver.grant(1).map_err(|error| GuestError {
                    code: "capability/matrix-stream-grant".into(),
                    message: format!("{error:?}"),
                })?;
            }
            let item = receiver
                .receive()
                .map_err(|error| GuestError {
                    code: "capability/matrix-stream-receive".into(),
                    message: format!("{error:?}"),
                })?
                .ok_or_else(|| GuestError {
                    code: "capability/matrix-stream-closed".into(),
                    message: "generated stream closed before one item arrived".into(),
                })?;
            let text = match item.nodes.first() {
                Some(ValueNode::Text(text)) => text.clone(),
                _ => {
                    return Err(GuestError {
                        code: "capability/matrix-stream-shape".into(),
                        message: "generated stream item is not text".into(),
                    });
                }
            };
            return Ok(generated_echo::response(&text, &suffix));
        }
        if callback == 5
            && self.command.as_deref()
                == Some("portable-capability-matrix-stream-destination")
        {
            let (text, suffix) = generated_echo::decode_request(call).map_err(|message| {
                GuestError {
                    code: "capability/matrix-stream-destination-request".into(),
                    message,
                }
            })?;
            let owner_transfers = u8::from(self.capability_owner.borrow().is_some());
            let borrowed_calls = 1u8;
            let callback_receipt = if let Some(receipt) = self.matrix_callback_receipt.borrow().clone() {
                receipt
            } else {
                let callback = self.capability_reference.borrow();
                let callback = callback.as_ref().ok_or_else(|| GuestError {
                    code: "capability/matrix-stream-missing-reference".into(),
                    message: "generated destination has no transferred callback reference".into(),
                })?;
                let callback_packet = generated_echo::request(&text, &suffix);
                let operation = callback.start(&callback_packet).map_err(|error| GuestError {
                    code: "capability/matrix-stream-callback-start".into(),
                    message: format!("{error:?}"),
                })?;
                let callback_response = operation.await_result().map_err(|error| GuestError {
                    code: "capability/matrix-stream-callback".into(),
                    message: format!("{error:?}"),
                })?;
                let receipt = match callback_response.nodes.last() {
                    Some(ValueNode::Text(receipt))
                        if receipt.starts_with("callback-entry|")
                            && receipt.ends_with(&format!("|borrow|{text}|1")) => receipt.clone(),
                    other => return Err(GuestError {
                        code: "capability/matrix-stream-callback-receipt".into(),
                        message: format!("unexpected source callback receipt for {text}: {other:?}"),
                    }),
                };
                let mut callback_payload = callback_response;
                callback_payload.nodes.pop();
                let decoded = generated_echo::decode_request(callback_payload).map_err(|message| {
                    GuestError {
                        code: "capability/matrix-stream-callback-shape".into(),
                        message,
                    }
                })?;
                if decoded != (text.clone(), suffix.clone()) {
                    return Err(GuestError {
                        code: "capability/matrix-stream-callback-shape".into(),
                        message: "generated callback did not preserve record/variant/bytes".into(),
                    });
                }
                self.matrix_callback_receipt.borrow_mut().replace(receipt.clone());
                receipt
            };
            let futures_settled = 1u8;
            let payload_validations = 1u8;
            let sender = self.capability_sender.borrow();
            let sender = sender.as_ref().ok_or_else(|| GuestError {
                code: "capability/matrix-stream-missing-sender".into(),
                message: "generated destination has no transferred sender".into(),
            })?;
            sender
                .send(&ValuePacket {
                    root: 0,
                    nodes: vec![ValueNode::Text(text.clone())],
                    resources: vec![],
                })
                .map_err(|error| GuestError {
                    code: "capability/matrix-stream-send".into(),
                    message: format!("{error:?}"),
                })?;
            let mut observation = vec![
                owner_transfers,
                borrowed_calls,
                payload_validations,
                futures_settled,
            ];
            observation.extend_from_slice(callback_receipt.as_bytes());
            return Ok(generated_echo::response(&text, &observation));
        }
        if matches!(callback, 9 | 14)
            && self.command.as_deref() == Some("portable-capability-matrix-stream-bootstrap")
        {
            let _role = if callback == 9 { "owner" } else { "borrow" };
            let (text, _) = generated_echo::decode_request(call.clone()).map_err(|message| {
                GuestError {
                    code: "capability/matrix-callback-request".into(),
                    message,
                }
            })?;
            let mut ledger = self.matrix_callback_entries.borrow_mut();
            let entry = MatrixCallbackEntry {
                source_identity: self.matrix_source_identity.clone(),
                endpoint_role: _role.into(),
                invocation_identity: text,
                ordinal: ledger.len() as u64 + 1,
            };
            ledger.push(entry.clone());
            let mut response = call;
            response
                .nodes
                .push(ValueNode::Text(callback_entry_receipt(&entry)));
            return Ok(response);
        }
        if callback == 10 && self.command.as_deref() == Some("portable-capability-consume") {
            let text = match call.nodes.get(2) {
                Some(ValueNode::Text(text)) => text.clone(),
                other => return Err(GuestError {
                    code: "capability/matrix-callback-request".into(),
                    message: format!("matrix callback has no variant text field: {other:?}"),
                }),
            };
            let mut response = call;
            let mut ledger = self.matrix_callback_entries.borrow_mut();
            let entry = MatrixCallbackEntry {
                source_identity: self.matrix_source_identity.clone(),
                endpoint_role: "borrow".into(),
                invocation_identity: text,
                ordinal: ledger.len() as u64 + 1,
            };
            ledger.push(entry.clone());
            response
                .nodes
                .push(ValueNode::Text(callback_entry_receipt(&entry)));
            return Ok(response);
        }
        if callback == 15 {
            let source_identity = generated_echo::decode_callback_ledger_request(call).map_err(|message| {
                GuestError {
                    code: "capability/matrix-ledger-query".into(),
                    message,
                }
            })?;
            if source_identity != self.matrix_source_identity {
                return Err(GuestError {
                    code: "capability/matrix-ledger-wrong-source".into(),
                    message: source_identity,
                });
            }
            return Ok(generated_echo::callback_ledger_response(
                &self.matrix_callback_entries.borrow(),
            ));
        }
        if callback == 12
            && matches!(self.command.as_deref(), Some("retained-waterfall-provider" | "retained-waterfall-double"))
        {
            let request = generated_echo::decode_request(call).map_err(|message| GuestError {
                code: "retained-waterfall/decode".into(),
                message,
            })?;
            if self.command.as_deref() == Some("retained-waterfall-double") {
                let packet = ValuePacket { root: 0, nodes: vec![ValueNode::Text(request.0)], resources: vec![] };
                let suspended = cordis::plugin::portable_event::start_waterfall(
                    &self.context,
                    &generated_lookup_event::lookup::contract(),
                    &packet,
                ).map_err(portable_event_callback_error)?;
                let outcome = cordis::plugin::portable_event::WaterfallOutcome::Success(suspended.args.clone());
                let first = suspended.suspension.resume(&outcome).map_err(portable_event_callback_error)?;
                let second = suspended.suspension.resume(&outcome);
                if !matches!(second, Err(cordis::plugin::portable_event::Error::AlreadyUsed)) {
                    return Err(GuestError { code: "retained-waterfall/second-resume".into(), message: format!("unexpected second resume: {second:?}") });
                }
                let value = generated_lookup_event::lookup::decode_args(first)
                    .map_err(portable_event_callback_error)?;
                return Ok(generated_echo::response(&value, &request.1));
            }
            let value = generated_lookup_event::lookup::waterfall(
                &self.context,
                request.0,
                |value| Ok(format!("{value}:wasm-active-tail")),
            )
            .map_err(portable_event_callback_error)?;
            return Ok(generated_echo::response(&value, &request.1));
        }
        if callback == 3 && self.command.as_deref() == Some("retained-context") {
            let generation = self.context.generation();
            if matches!(
                call.nodes.get(call.root as usize),
                Some(ValueNode::Text(value)) if value == "spin"
            ) {
                loop {
                    core::hint::spin_loop();
                }
            }
            let output = ValuePacket {
                root: 0,
                nodes: vec![ValueNode::Text(format!("g{generation}:post-activation"))],
                resources: vec![],
            };
            cordis::plugin::service::provide(&self.context, 11, &output).map_err(|message| {
                GuestError {
                    code: "retained-context/provide".into(),
                    message,
                }
            })?;
            return Ok(output);
        }
        if callback == 9
            && matches!(call.nodes.first(), Some(ValueNode::Text(value)) if value == "operation-spin")
        {
            loop {
                core::hint::spin_loop();
            }
        }
        if callback == 5
            && matches!(
                self.command.as_deref(),
                Some("portable-stream-source" | "portable-stream-source-retain")
            )
        {
            let index = self.stream_credit_granted.get();
            self.stream_credit_granted.set(index + 1);
            let slot = if index == 0 {
                &self.capability_receiver
            } else {
                &self.capability_receiver_secondary
            };
            let mut receiver = slot.borrow_mut();
            let receiver = receiver.as_mut().ok_or_else(|| GuestError {
                code: "stream/missing-receiver".into(),
                message: format!("stream source has no receiver {index}"),
            })?;
            receiver.grant(1).map_err(|error| GuestError {
                code: "stream/grant".into(),
                message: format!("{error:?}"),
            })?;
            return receiver
                .receive()
                .map_err(|error| GuestError {
                    code: "stream/receive".into(),
                    message: format!("{error:?}"),
                })?
                .ok_or_else(|| GuestError {
                    code: "stream/missing-item".into(),
                    message: "stream closed without the sent item".into(),
                });
        }
        if callback == 7
            && matches!(
                self.command.as_deref(),
                Some(
                    "portable-stream-destination-flow"
                        | "portable-stream-destination-flow-retain"
                )
            )
        {
            let sender = self.capability_sender.borrow();
            let sender = sender.as_ref().ok_or_else(|| GuestError {
                code: "stream/missing-sender".into(),
                message: "destination has no transferred stream sender".into(),
            })?;
            sender.send(&call).map_err(|error| GuestError {
                code: "stream/send".into(),
                message: format!("{error:?}"),
            })?;
            return Ok(call);
        }
        if callback == 3 && self.command.as_deref() == Some("portable-stream-destination-query") {
            let sender = self.capability_sender.borrow();
            let sender = sender.as_ref().ok_or_else(|| GuestError {
                code: "stream/missing-sender".into(),
                message: "query destination has no transferred stream sender".into(),
            })?;
            sender.send(&call).map_err(|error| GuestError {
                code: "stream/send".into(),
                message: format!("{error:?}"),
            })?;
            return Ok(call);
        }
        if self.command.as_deref() == Some("disposer-error") {
            return Err(GuestError {
                code: "disposer".into(),
                message: "requested disposer error".into(),
            });
        }
        if matches!(
            call.nodes.get(call.root as usize),
            Some(ValueNode::Text(command)) if command == "spin"
        ) {
            loop {
                core::hint::spin_loop();
            }
        }
        if callback == 3 && self.command.as_deref() == Some("portable-consume") {
            let portable = self.portable.borrow();
            let reference = portable.as_ref().ok_or_else(|| GuestError {
                code: "portable/missing-reference".into(),
                message: "portable Service reference was not retained".into(),
            })?;
            let domain_failure = matches!(
                call.nodes.first(),
                Some(ValueNode::Text(command)) if command == "domain-error"
            );
            let request_text = if domain_failure {
                "fail-wasm"
            } else {
                "retained-wasm"
            };
            let response = match reference.invoke(&generated_echo::request(request_text, &[4, 5, 6])) {
                Ok(response) => response,
                Err(cordis::plugin::portable_service::Error::ProviderFailure(failure)) => {
                    return Ok(ValuePacket {
                        root: 0,
                        nodes: vec![ValueNode::Text(format!(
                            "provider:{}:{}",
                            failure.code, failure.message
                        ))],
                        resources: vec![],
                    });
                }
                Err(cordis::plugin::portable_service::Error::StaleOccurrence(_)) => {
                    return Ok(ValuePacket {
                        root: 0,
                        nodes: vec![ValueNode::Text("portable:stale-occurrence".into())],
                        resources: vec![],
                    });
                }
                Err(cordis::plugin::portable_service::Error::StaleGeneration(_)) => {
                    return Ok(ValuePacket {
                        root: 0,
                        nodes: vec![ValueNode::Text("portable:stale-generation".into())],
                        resources: vec![],
                    });
                }
                Err(error) => {
                    return Ok(ValuePacket {
                        root: 0,
                        nodes: vec![ValueNode::Text(format!("{error:?}"))],
                        resources: vec![],
                    });
                }
            };
            generated_echo::decode_response(response).map_err(|message| GuestError {
                code: "portable/retained-decode".into(),
                message,
            })?;
        }
        if callback == 3
            && matches!(
                self.command.as_deref(),
                Some(
                    "portable-capability-consume"
                        | "portable-capability-self"
                        | "portable-capability-cleanup-spin"
                        | "portable-capability-cleanup-error"
                        | "portable-capability-cleanup-trap"
                )
            )
        {
            let owner = match self.capability_owner.borrow_mut().take() {
                Some(owner) => owner,
                None if self.command.as_deref() == Some("portable-capability-cleanup-spin") => {
                    loop {
                        core::hint::spin_loop();
                    }
                }
                None => {
                    return Err(GuestError {
                        code: "capability/missing-owner".into(),
                        message: "source owner was already moved".into(),
                    });
                }
            };
            let service = self.capability_service.borrow();
            let service = service.as_ref().ok_or_else(|| GuestError {
                code: "capability/missing-service".into(),
                message: "destination Service reference was not retained".into(),
            })?;
            let borrow = self.capability_reference.borrow();
            let borrow = borrow.as_ref().ok_or_else(|| GuestError {
                code: "capability/missing-borrow".into(),
                message: "source borrow was not retained".into(),
            })?;
            if let cordis::plugin::portable_service::CallResult::Refused((
                error,
                mut owners,
                _,
                _,
            )) =
                service.invoke_call(
                    &generated_echo::request("capability", &[1, 2, 3]),
                    vec![owner],
                    &[borrow],
                    vec![],
                    vec![],
                )
            {
                *self.capability_owner.borrow_mut() = owners.pop();
                return Err(GuestError {
                    code: "capability/refused".into(),
                    message: format!("{error:?}"),
                });
            }
        }
        if callback == 9 && matches!(call.nodes.first(), Some(ValueNode::Unit)) {
            match self.command.as_deref() {
                Some("portable-capability-cleanup-error") => {
                    return Err(GuestError {
                        code: "capability/cleanup-refused".into(),
                        message: "requested generated cleanup failure".into(),
                    });
                }
                Some("portable-capability-cleanup-trap") => {
                    panic!("requested generated cleanup trap");
                }
                _ => {}
            }
        }
        if callback == 5
            && matches!(
                self.command.as_deref(),
                Some("portable-provide" | "portable-self-invoke")
            )
        {
            let (text, suffix) = generated_echo::decode_request(call).map_err(|message| GuestError {
                code: "portable/request-shape".into(),
                message,
            })?;
            if text == "spin-wasm-provider" {
                loop {
                    core::hint::spin_loop();
                }
            }
            if text == "trap-wasm-provider" {
                panic!("requested Wasm provider trap");
            }
            if matches!(text.as_str(), "fail-wasm-provider" | "fail-wasm" | "domain") {
                return Err(GuestError {
                    code: "echo/wasm-refused".into(),
                    message: "requested Wasm provider failure".into(),
                });
            }
            let bytes = suffix.into_iter().rev().collect::<Vec<_>>();
            return Ok(generated_echo::response(&format!("{text}!"), &bytes));
        }
        if matches!((self.command.as_deref(), callback), (Some("portable-event-observer"), 16) | (Some("portable-event-mapper"), 17)) {
            use generated_lookup_event::lookup;
            let value = lookup::decode_args(call).map_err(portable_event_callback_error)?;
            return if callback == 16 {
                if value == "observe-error" {
                    Err(GuestError {
                        code: "lookup/wasm-observed".into(),
                        message: "Wasm observer received the arguments".into(),
                    })
                } else {
                    Ok(ValuePacket { root: 0, nodes: vec![ValueNode::Unit], resources: vec![] })
                }
            } else {
                Ok(lookup::encode_args(format!("{value}:wasm-mapped")))
            };
        }
        if callback == 6 && self.command.as_deref() == Some("portable-event-provide") {
            let value = generated_lookup_event::lookup::decode_args(call)
                .map_err(portable_event_callback_error)?;
            if value == "trap-wasm-event-provider" {
                panic!("requested Wasm Event provider trap");
            }
            if matches!(value.as_str(), "domain-wasm-provider" | "domain" | "domain-wasm") {
                return Err(GuestError {
                    code: "lookup/wasm-refused".into(),
                    message: "Wasm responder refused the lookup".into(),
                });
            }
            if value == "spin-wasm-event-provider" {
                loop {
                    core::hint::spin_loop();
                }
            }
            let output = if value == "invalid-output-from-wasm" {
                "invalid-output".into()
            } else {
                format!("{value}:wasm")
            };
            return generated_lookup_event::lookup::encode_output(output)
                .map_err(portable_event_callback_error);
        }
        if callback == 4
            && matches!(
                self.command.as_deref(),
                Some(
                    "portable-capability-provider"
                        | "portable-capability-provider-retain"
                        | "portable-capability-matrix-provider-retain"
                )
            )
        {
            if self.command.as_deref() == Some("portable-capability-matrix-provider-retain")
                && let Some(sender) = self.capability_sender.borrow().as_ref()
            {
                sender.send(&call).map_err(|error| GuestError {
                    code: "capability/matrix-send".into(),
                    message: format!("{error:?}"),
                })?;
                return Ok(call);
            }
            if matches!(
                self.command.as_deref(),
                Some(
                    "portable-capability-provider-retain"
                        | "portable-capability-matrix-provider-retain"
                )
            )
                && let Some(operation) = self.capability_operation.borrow_mut().take()
            {
                self.capability_restart_probe.set(2);
                return operation.await_result().map_err(|error| GuestError {
                    code: "capability/retained-operation".into(),
                    message: format!("{error:?}"),
                });
            }
            if matches!(
                self.command.as_deref(),
                Some(
                    "portable-capability-provider-retain"
                        | "portable-capability-matrix-provider-retain"
                )
            )
                && self.capability_restart_probe.get() == 2
            {
                self.capability_restart_probe.set(3);
                let reference = self.capability_reference.borrow();
                let reference = reference.as_ref().ok_or_else(|| GuestError {
                    code: "capability/missing-retained-reference".into(),
                    message: "destination does not retain the admitted reference".into(),
                })?;
                return reference
                    .start(&call)
                    .and_then(|operation| operation.await_result())
                    .map_err(|error| GuestError {
                        code: "capability/retained-reference".into(),
                        message: format!("{error:?}"),
                    });
            }
            let owner = self.capability_owner.borrow_mut().take().ok_or_else(|| GuestError {
                code: "capability/missing-owner".into(),
                message: "destination does not retain a transferred owner".into(),
            })?;
            let reference = owner.borrow_reference().map_err(|error| GuestError {
                code: "capability/borrow".into(),
                message: format!("{error:?}"),
            })?;
            let operation = reference.start(&call).map_err(|error| GuestError {
                code: "capability/start".into(),
                message: format!("{error:?}"),
            })?;
            if matches!(
                self.command.as_deref(),
                Some(
                    "portable-capability-provider-retain"
                        | "portable-capability-matrix-provider-retain"
                )
            ) {
                *self.capability_operation.borrow_mut() = Some(operation);
                *self.capability_owner.borrow_mut() = Some(owner);
                return Ok(call);
            }
            let result = operation.await_result().map_err(|error| GuestError {
                code: "capability/await".into(),
                message: format!("{error:?}"),
            })?;
            let borrowed = self.capability_reference.borrow_mut().take().ok_or_else(|| GuestError {
                code: "capability/missing-borrow".into(),
                message: "destination does not retain the admitted borrow".into(),
            })?;
            borrowed
                .start(&call)
                .and_then(|operation| operation.await_result())
                .map_err(|error| GuestError {
                    code: "capability/borrowed-operation".into(),
                    message: format!("{error:?}"),
                })?;
            owner.release().map_err(|error| GuestError {
                code: "capability/release".into(),
                message: format!("{error:?}"),
            })?;
            return Ok(result);
        }
        Ok(call)
    }

    fn invoke_around(
        &self,
        callback: u32,
        call: ValuePacket,
        next: cordis::plugin::portable_event::Continuation,
    ) -> Result<ValuePacket, cordis::plugin::portable_event::AroundError> {
        use cordis::plugin::portable_event::AroundError;
        if callback != 10
            || !matches!(self.command.as_deref(), Some("portable-event-around" | "portable-event-around-controlled" | "portable-event-around-retained"))
        {
            return Err(AroundError::Guest(GuestError {
                code: "portable-event/unexpected-around-callback".into(),
                message: format!("unexpected Around callback {callback}"),
            }));
        }
        let value = generated_lookup_event::lookup::decode_args(call)
            .map_err(portable_event_callback_error)
            .map_err(AroundError::Guest)?;
        let next = generated_lookup_event::lookup::Next::from_resource(next);
        let output = next
            .call(format!("{value}:wasm-before"))
            .map_err(AroundError::Continuation)?;
        if value == "matrix-failure" {
            return Err(AroundError::Guest(GuestError {
                code: "matrix/around-wasm".into(),
                message: "Wasm Around provider refused after Next".into(),
            }));
        }
        if value == "matrix-codec" {
            return generated_lookup_event::lookup::encode_output("invalid-output".into())
                .map_err(portable_event_callback_error)
                .map_err(AroundError::Guest);
        }
        if value == "matrix-panic" {
            panic!("Wasm Around provider panic");
        }
        if self.command.as_deref() == Some("portable-event-around-controlled") {
            let registration = self.event_registration.borrow();
            let registration = registration.as_ref().expect("controlled listener capability");
            registration.remove().map_err(|error| AroundError::Guest(GuestError {
                code: "portable-event/remove".into(),
                message: format!("{error:?}"),
            }))?;
            match registration.remove() {
                Err(cordis::plugin::portable_event::ListenerRegistrationError::AlreadyRemoved) => {}
                other => return Err(AroundError::Guest(GuestError {
                    code: "portable-event/repeated-remove".into(),
                    message: format!("{other:?}"),
                })),
            }
        }
        if value == "double-next" {
            let error = next
                .call(value)
                .expect_err("portable continuation must be single use");
            if self.command.as_deref() == Some("portable-event-around-retained") {
                if !matches!(error, cordis::plugin::portable_event::ContinuationError::AlreadyUsed) {
                    return Err(AroundError::Guest(GuestError {
                        code: "portable-event/unexpected-second-next".into(),
                        message: format!("{error:?}"),
                    }));
                }
                return generated_lookup_event::lookup::encode_output(format!(
                    "{output}:second=AlreadyUsed"
                ))
                .map_err(portable_event_callback_error)
                .map_err(AroundError::Guest);
            }
            return generated_lookup_event::lookup::encode_output(format!(
                "{output}:second={error:?}"
            ))
            .map_err(portable_event_callback_error)
            .map_err(AroundError::Guest);
        }
        generated_lookup_event::lookup::encode_output(format!("{output}:wasm-after"))
            .map_err(portable_event_callback_error)
            .map_err(AroundError::Guest)
    }

    fn invoke_capability(
        &self,
        _callback: u32,
        call: ValuePacket,
        mut owners: Vec<cordis::plugin::portable_capability::CapabilityOwner>,
        mut borrows: Vec<cordis::plugin::portable_capability::CapabilityReference>,
        mut senders: Vec<cordis::plugin::portable_capability::CapabilityStreamSender>,
        mut receivers: Vec<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
    ) -> Result<ValuePacket, GuestError> {
        if self.command.as_deref() == Some("portable-capability-matrix-stream-controller") {
            if generated_echo::stream_control_phase(
                owners.len(),
                borrows.len(),
                senders.len(),
                receivers.len(),
            ) != Ok(generated_echo::StreamControlPhase::Bootstrap)
            {
                return Err(GuestError {
                    code: "capability/matrix-stream-claim-shape".into(),
                    message: "generated stream controller requires the bootstrap claim shape"
                        .into(),
                });
            }
            let owner = owners.pop().ok_or_else(|| GuestError {
                code: "capability/matrix-stream-missing-owner".into(),
                message: "generated stream controller requires one owner".into(),
            })?;
            let reference = owner.borrow_reference().map_err(|error| GuestError {
                code: "capability/matrix-stream-borrow".into(),
                message: format!("{error:?}"),
            })?;
            let (sender, receiver) = reference.open_stream(0).map_err(|error| GuestError {
                code: "capability/matrix-stream-open".into(),
                message: format!("{error:?}"),
            })?;
            let halves = generated_echo::assign_stream_control_halves(sender, receiver);
            let service = self.capability_service.borrow();
            let service = service.as_ref().ok_or_else(|| GuestError {
                code: "capability/matrix-stream-missing-destination".into(),
                message: "generated stream controller cannot resolve destination".into(),
            })?;
            let borrowed = borrows.iter().collect::<Vec<_>>();
            let destination_owners = vec![owner];
            let destination_senders = vec![halves.destination];
            let destination_receivers = vec![];
            if generated_echo::stream_control_phase(
                destination_owners.len(),
                borrowed.len(),
                destination_senders.len(),
                destination_receivers.len(),
            )
                != Ok(generated_echo::StreamControlPhase::Destination)
            {
                return Err(GuestError {
                    code: "capability/matrix-stream-destination-shape".into(),
                    message: "generated destination claim shape mismatch".into(),
                });
            }
            match service.invoke_call(
                &call,
                destination_owners,
                &borrowed,
                destination_senders,
                destination_receivers,
            ) {
                cordis::plugin::portable_service::CallResult::Success(response) => {
                    *self.capability_receiver.borrow_mut() = Some(halves.source);
                    *self.capability_reference.borrow_mut() = Some(reference);
                    return Ok(response);
                }
                cordis::plugin::portable_service::CallResult::Refused((error, _, _, _)) => {
                    return Err(GuestError {
                        code: "capability/matrix-stream-transfer-refused".into(),
                        message: format!("{error:?}"),
                    });
                }
            }
        }
        if let Some(owner) = owners.pop() {
            *self.capability_owner.borrow_mut() = Some(owner);
            if matches!(
                self.command.as_deref(),
                Some(
                    "portable-capability-provider-retain"
                        | "portable-capability-matrix-provider-retain"
                )
            ) {
                self.capability_restart_probe.set(0);
            }
        }
        *self.capability_reference.borrow_mut() = borrows.pop();
        if self.command.as_deref() == Some("portable-stream-destination-flow-retain") {
            if self.capability_sender.borrow().is_none() {
                *self.capability_sender.borrow_mut() = senders.pop();
            }
        } else {
            *self.capability_sender.borrow_mut() = senders.pop();
        }
        if self.command.as_deref() != Some("portable-stream-source-retain")
            || self.capability_receiver.borrow().is_none()
        {
            *self.capability_receiver.borrow_mut() = receivers.pop();
        }
        if matches!(
            self.command.as_deref(),
            Some("portable-stream-source" | "portable-stream-source-retain")
        )
            && self.capability_receiver.borrow().is_none()
        {
            let owner = self.capability_owner.borrow();
            let owner = owner.as_ref().ok_or_else(|| GuestError {
                code: "stream/missing-owner".into(),
                message: "stream source has no transferred owner".into(),
            })?;
            let reference = owner.borrow_reference().map_err(|error| GuestError {
                code: "stream/borrow".into(),
                message: format!("{error:?}"),
            })?;
            for secondary in [false, true] {
                let (sender, receiver) = reference.open_stream(0).map_err(|error| GuestError {
                    code: "stream/open".into(),
                    message: format!("{error:?}"),
                })?;
                let service_slot = if secondary {
                    &self.capability_service_secondary
                } else {
                    &self.capability_service
                };
                let service = service_slot.borrow();
                let service = service.as_ref().ok_or_else(|| GuestError {
                    code: "stream/missing-service".into(),
                    message: "stream source has no destination Service".into(),
                })?;
                match service.invoke_call(&call, vec![], &[], vec![sender], vec![]) {
                    cordis::plugin::portable_service::CallResult::Success(_) => {
                        if secondary {
                            *self.capability_receiver_secondary.borrow_mut() = Some(receiver);
                        } else {
                            *self.capability_receiver.borrow_mut() = Some(receiver);
                        }
                    }
                    cordis::plugin::portable_service::CallResult::Refused((error, _, _, _)) => {
                        return Err(GuestError {
                            code: "stream/transfer-refused".into(),
                            message: format!("{error:?}"),
                        });
                    }
                }
            }
            *self.capability_reference.borrow_mut() = Some(reference);
        }
        if self.command.as_deref() == Some("portable-capability-matrix-provider-retain") {
            let (text, suffix) = generated_echo::decode_request(call).map_err(|message| {
                GuestError {
                    code: "capability/matrix-request".into(),
                    message,
                }
            })?;
            return Ok(generated_echo::response(&format!("retained:{text}"), &suffix));
        }
        if self.command.as_deref()
            == Some("portable-capability-matrix-stream-destination")
        {
            let (text, suffix) = generated_echo::decode_request(call).map_err(|message| {
                GuestError {
                    code: "capability/matrix-stream-bootstrap-request".into(),
                    message,
                }
            })?;
            return Ok(generated_echo::response(&format!("retained:{text}"), &suffix));
        }
        Ok(call)
    }

    fn close(&self, _reason: CloseReason) -> Result<(), GuestError> {
        if self.command.as_deref() == Some("portable-event-around-retained") {
            let registration = self.event_registration.borrow();
            let registration = registration.as_ref().ok_or_else(|| GuestError {
                code: "portable-event/missing-retained-registration".into(),
                message: "retained listener capability is absent during close".into(),
            })?;
            match registration.remove() {
                Err(cordis::plugin::portable_event::ListenerRegistrationError::StaleGeneration) => {}
                other => return Err(GuestError {
                    code: "portable-event/retained-registration-not-stale".into(),
                    message: format!("{other:?}"),
                }),
            }
        }
        self.portable.borrow_mut().take();
        self.capability_owner.borrow_mut().take();
        self.capability_service.borrow_mut().take();
        self.capability_service_secondary.borrow_mut().take();
        self.capability_borrow_owner.borrow_mut().take();
        self.capability_reference.borrow_mut().take();
        self.capability_operation.borrow_mut().take();
        self.capability_sender.borrow_mut().take();
        self.capability_receiver.borrow_mut().take();
        self.capability_receiver_secondary.borrow_mut().take();
        if self.command.as_deref() == Some("close-spin") {
            loop {
                core::hint::spin_loop();
            }
        }
        Ok(())
    }
}

impl Guest for Component {
    type PluginInstance = Instance;

    fn descriptor() -> PluginDescriptor {
        PluginDescriptor {
            id: "cordis.fixture.rust".into(),
            world_coordinate: "cordis:plugin/plugin@0.1.0".into(),
            value_schema: "cordis:value-packet@0.1.0".into(),
            services: vec![
                ServiceDeclaration { id: 10, name: "cordis.wasm.input".into(), contract: contract("input") },
                ServiceDeclaration { id: 11, name: "cordis.wasm.output".into(), contract: contract("output") },
            ],
            events: vec![
                EventDeclaration { id: 20, name: "cordis.wasm.query".into(), args: contract("query-args"), output: contract("query-output") },
                EventDeclaration { id: 21, name: "cordis.wasm.flow".into(), args: contract("flow-args"), output: contract("flow-output") },
            ],
            effect_contracts: vec![7, 8],
        }
    }

    fn activate(context: Context, config: ValuePacket) -> Result<PluginInstance, GuestError> {
        let ctx = &context;
        let mut portable = None;
        let mut capability_owner = None;
        let mut capability_service = None;
        let mut capability_service_secondary = None;
        let mut capability_borrow_owner = None;
        let mut capability_reference = None;
        if let Some(ValueNode::Text(command)) = config.nodes.first() {
            match command.as_str() {
                "trap" => panic!("fixture trap"),
                "spin" => loop { std::hint::spin_loop() },
                "guest-error" => return Err(GuestError {
                    code: "fixture".into(),
                    message: "requested guest error".into(),
                }),
                _ => {}
            }
        }
        cordis::plugin::effect::register(ctx, 8, 2)
            .map_err(|message| GuestError {
                code: "register".into(),
                message,
            })?;
        cordis::plugin::effect::register(ctx, 7, 1)
            .map_err(|message| GuestError { code: "register".into(), message })?;
        if let Some(ValueNode::Text(command)) = config.nodes.first() {
            if command == "register-then-error" {
                return Err(GuestError { code: "after-register".into(), message: "requested".into() });
            }
            if command == "register-then-trap" { panic!("trap after registration"); }
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "core-bridge") {
            let input = cordis::plugin::service::consume(ctx, 10).map_err(|message| GuestError { code: "consume".into(), message })?;
            cordis::plugin::service::provide(ctx, 11, &input).map_err(|message| GuestError { code: "provide".into(), message })?;
            cordis::plugin::event::register(ctx, EventListenerKind::Responder, 20, 3)
                .map_err(|message| GuestError { code: "responder".into(), message })?;
            cordis::plugin::event::register(ctx, EventListenerKind::Mapper, 21, 4)
                .map_err(|message| GuestError { code: "mapper".into(), message })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "retained-context") {
            cordis::plugin::event::register(ctx, EventListenerKind::Responder, 20, 3)
                .map_err(|message| GuestError {
                    code: "retained-context/register".into(),
                    message,
                })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if matches!(command.as_str(), "retained-waterfall-provider" | "retained-waterfall-double")) {
            generated_echo::provide(ctx, 12).map_err(|error| GuestError {
                code: "retained-waterfall/provide".into(),
                message: format!("{error:?}"),
            })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-consume-mismatch") {
            let mut wrong = generated_echo::contract();
            wrong.schema_sha256 = "0000000000000000000000000000000000000000000000000000000000000000".into();
            let error = cordis::plugin::portable_service::resolve(
                ctx,
                generated_echo::SERVICE,
                &wrong,
            )
            .expect_err("mismatched portable contract must be refused");
            let service = match error {
                cordis::plugin::portable_service::Error::ContractMismatch(service) => service,
                other => return Err(GuestError {
                    code: "portable/unexpected-mismatch-error".into(),
                    message: format!("{other:?}"),
                }),
            };
            let packet = ValuePacket {
                root: 0,
                nodes: vec![
                    ValueNode::Fields(vec![("kind".into(), 1), ("service".into(), 2)]),
                    ValueNode::Text("contractMismatch".into()),
                    ValueNode::Text(service),
                ],
                resources: vec![],
            };
            cordis::plugin::service::provide(ctx, 11, &packet).map_err(|message| GuestError {
                code: "portable/publish-contract-mismatch".into(),
                message,
            })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-consume") {
            let reference = cordis::plugin::portable_service::resolve(
                ctx,
                generated_echo::SERVICE,
                &generated_echo::contract(),
            )
            .map_err(|error| GuestError {
                code: "portable/resolve".into(),
                message: format!("{error:?}"),
            })?;
            let response = reference
                .invoke(&generated_echo::request("from-wasm", &[1, 2, 3]))
                .map_err(|error| GuestError {
                    code: "portable/invoke".into(),
                    message: format!("{error:?}"),
                })?;
            let (text, bytes) = generated_echo::decode_response(response).map_err(|message| {
                GuestError {
                    code: "portable/decode".into(),
                    message,
                }
            })?;
            let output = ValuePacket {
                root: 0,
                nodes: vec![
                    ValueNode::Fields(vec![("text".into(), 1), ("bytes".into(), 2)]),
                    ValueNode::Text(text),
                    ValueNode::Bytes(bytes),
                ],
                resources: vec![],
            };
            cordis::plugin::service::provide(ctx, 11, &output).map_err(|message| GuestError {
                code: "portable/publish-result".into(),
                message,
            })?;
            portable = Some(reference);
            cordis::plugin::event::register(ctx, EventListenerKind::Responder, 20, 3)
                .map_err(|message| GuestError {
                    code: "portable/register-responder".into(),
                    message,
                })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if matches!(command.as_str(), "portable-provide" | "portable-capability-provider" | "portable-capability-provider-retain" | "portable-capability-matrix-provider-retain" | "portable-capability-matrix-stream-destination" | "portable-capability-self")) {
            generated_echo::provide(ctx, 5)
            .map_err(|error| GuestError {
                code: "portable/provide".into(),
                message: format!("{error:?}"),
            })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-capability-matrix-stream-controller") {
            generated_echo::provide_stream_control(ctx, 8).map_err(|error| GuestError {
                code: "capability/matrix-stream-provide-control".into(),
                message: format!("{error:?}"),
            })?;
            capability_service = Some(cordis::plugin::portable_service::resolve(
                ctx,
                generated_echo::SERVICE,
                &generated_echo::contract(),
            ).map_err(|error| GuestError {
                code: "capability/matrix-stream-resolve-destination".into(),
                message: format!("{error:?}"),
            })?);
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-capability-matrix-stream-bootstrap") {
            generated_echo::provide_callback_ledger(ctx, 15).map_err(|error| GuestError {
                code: "capability/matrix-ledger-provide".into(),
                message: format!("{error:?}"),
            })?;
            let service = generated_echo::resolve_stream_control(ctx).map_err(|error| GuestError {
                code: "capability/matrix-stream-resolve-control".into(),
                message: format!("{error:?}"),
            })?;
            let owner = cordis::plugin::portable_capability::issue(
                ctx,
                &generated_echo::capability_owner_contract(),
                9,
            ).map_err(|error| GuestError {
                code: "capability/matrix-stream-issue-owner".into(),
                message: format!("{error:?}"),
            })?;
            let borrow_owner = cordis::plugin::portable_capability::issue(
                ctx,
                &generated_echo::capability_borrow_contract(),
                14,
            ).map_err(|error| GuestError {
                code: "capability/matrix-stream-issue-borrow".into(),
                message: format!("{error:?}"),
            })?;
            let borrowed = borrow_owner.borrow_reference().map_err(|error| GuestError {
                code: "capability/matrix-stream-borrow-reference".into(),
                message: format!("{error:?}"),
            })?;
            match service.invoke_call(
                &generated_echo::request("wasm-source", &[1, 2, 3]),
                vec![owner],
                &[&borrowed],
                vec![],
                vec![],
            ) {
                cordis::plugin::portable_service::CallResult::Success(_) => {}
                cordis::plugin::portable_service::CallResult::Refused((error, _, _, _)) => {
                    return Err(GuestError {
                        code: "capability/matrix-stream-bootstrap-refused".into(),
                        message: format!("{error:?}"),
                    });
                }
            }
            capability_borrow_owner = Some(borrow_owner);
            capability_reference = Some(borrowed);
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if matches!(command.as_str(), "portable-capability-provider" | "portable-capability-provider-retain" | "portable-capability-matrix-provider-retain")) {
            cordis::plugin::event::register(ctx, EventListenerKind::Mapper, 21, 4)
                .map_err(|message| GuestError { code: "capability/register-mapper".into(), message })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if matches!(command.as_str(), "portable-stream-destination-flow" | "portable-stream-destination-flow-retain")) {
            cordis::plugin::portable_service::provide(
                ctx,
                STREAM_DESTINATION_SERVICE,
                &stream_service_contract(),
                5,
            )
            .map_err(|error| GuestError {
                code: "stream/provide-destination".into(),
                message: format!("{error:?}"),
            })?;
            cordis::plugin::event::register(ctx, EventListenerKind::Mapper, 21, 7)
                .map_err(|message| GuestError { code: "stream/register-mapper".into(), message })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-stream-destination-query") {
            cordis::plugin::portable_service::provide(
                ctx,
                STREAM_DESTINATION_QUERY_SERVICE,
                &stream_service_contract(),
                5,
            )
            .map_err(|error| GuestError {
                code: "stream/provide-query-destination".into(),
                message: format!("{error:?}"),
            })?;
            cordis::plugin::event::register(ctx, EventListenerKind::Responder, 20, 3)
                .map_err(|message| GuestError { code: "stream/register-query".into(), message })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if matches!(command.as_str(), "portable-stream-source" | "portable-stream-source-retain")) {
            cordis::plugin::portable_service::provide(
                ctx,
                STREAM_SOURCE_SERVICE,
                &stream_service_contract(),
                5,
            )
            .map_err(|error| GuestError {
                code: "stream/provide-source".into(),
                message: format!("{error:?}"),
            })?;
            capability_service = Some(cordis::plugin::portable_service::resolve(
                ctx,
                STREAM_DESTINATION_SERVICE,
                &stream_service_contract(),
            ).map_err(|error| GuestError {
                code: "stream/resolve-destination".into(),
                message: format!("{error:?}"),
            })?);
            capability_service_secondary = Some(cordis::plugin::portable_service::resolve(
                ctx,
                STREAM_DESTINATION_QUERY_SERVICE,
                &stream_service_contract(),
            ).map_err(|error| GuestError {
                code: "stream/resolve-query-destination".into(),
                message: format!("{error:?}"),
            })?);
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-stream-origin") {
            let service = cordis::plugin::portable_service::resolve(
                ctx,
                STREAM_SOURCE_SERVICE,
                &stream_service_contract(),
            ).map_err(|error| GuestError {
                code: "stream/resolve-source".into(),
                message: format!("{error:?}"),
            })?;
            let owner = cordis::plugin::portable_capability::issue(
                ctx,
                &generated_echo::capability_stream_contract(),
                9,
            ).map_err(|error| GuestError {
                code: "stream/issue".into(),
                message: format!("{error:?}"),
            })?;
            if let cordis::plugin::portable_service::CallResult::Refused((error, _, _, _)) =
                service.invoke_call(&config, vec![owner], &[], vec![], vec![])
            {
                return Err(GuestError {
                    code: "stream/bootstrap-refused".into(),
                    message: format!("{error:?}"),
                });
            }
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if matches!(command.as_str(), "portable-capability-consume" | "portable-capability-self" | "portable-capability-cleanup-spin" | "portable-capability-cleanup-error" | "portable-capability-cleanup-trap")) {
            if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-capability-consume") {
                generated_echo::provide_callback_ledger(ctx, 15).map_err(|error| GuestError {
                    code: "capability/matrix-ledger-provide".into(),
                    message: format!("{error:?}"),
                })?;
            }
            capability_service = Some(cordis::plugin::portable_service::resolve(
                ctx,
                generated_echo::SERVICE,
                &generated_echo::contract(),
            )
            .map_err(|error| GuestError {
                code: "capability/resolve".into(),
                message: format!("{error:?}"),
            })?);
            capability_owner = Some(cordis::plugin::portable_capability::issue(
                ctx,
                &generated_echo::capability_owner_contract(),
                9,
            )
            .map_err(|error| GuestError {
                code: "capability/issue".into(),
                message: format!("{error:?}"),
            })?);
            let borrow_callback = if matches!(
                config.nodes.first(),
                Some(ValueNode::Text(command))
                    if matches!(
                        command.as_str(),
                        "portable-capability-cleanup-error"
                            | "portable-capability-cleanup-trap"
                    )
            ) {
                9
            } else {
                10
            };
            let borrow_owner = cordis::plugin::portable_capability::issue(
                ctx,
                &generated_echo::capability_borrow_contract(),
                borrow_callback,
            )
            .map_err(|error| GuestError {
                code: "capability/issue-borrow".into(),
                message: format!("{error:?}"),
            })?;
            capability_reference = Some(borrow_owner.borrow_reference().map_err(|error| GuestError {
                code: "capability/borrow-source".into(),
                message: format!("{error:?}"),
            })?);
            capability_borrow_owner = Some(borrow_owner);
            cordis::plugin::event::register(ctx, EventListenerKind::Responder, 20, 3)
                .map_err(|message| GuestError { code: "capability/register".into(), message })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-self-invoke") {
            generated_echo::provide(ctx, 5).map_err(|error| GuestError {
                code: "portable/provide".into(),
                message: format!("{error:?}"),
            })?;
            let reference = cordis::plugin::portable_service::resolve(
                ctx,
                generated_echo::SERVICE,
                &generated_echo::contract(),
            )
            .map_err(|error| GuestError {
                code: "portable/self-resolve".into(),
                message: format!("{error:?}"),
            })?;
            let error = reference
                .invoke(&generated_echo::request("self", &[]))
                .expect_err("serialized Wasm Store reentry must be refused");
            let cordis::plugin::portable_service::Error::ExecutionDomainReentryUnsupported(
                service,
            ) = error
            else {
                return Err(GuestError {
                    code: "portable/self-classification".into(),
                    message: format!("{error:?}"),
                });
            };
            let output = ValuePacket {
                root: 0,
                nodes: vec![ValueNode::Text(format!(
                    "execution-domain-reentry-unsupported:{service}"
                ))],
                resources: vec![],
            };
            cordis::plugin::service::provide(ctx, 11, &output).map_err(|message| GuestError {
                code: "portable/self-result".into(),
                message,
            })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-query") {
            let output = generated_lookup_event::lookup::query(ctx, "from-wasm-event".into())
                .map_err(|error| GuestError {
                    code: "portable-event/query".into(),
                    message: format!("{error:?}"),
                })?
                .ok_or_else(|| GuestError {
                    code: "portable-event/unanswered".into(),
                    message: "generated portable Event query was unanswered".into(),
                })?;
            let packet = ValuePacket {
                root: 0,
                nodes: vec![ValueNode::Text(output)],
                resources: vec![],
            };
            cordis::plugin::service::provide(ctx, 11, &packet).map_err(|message| GuestError {
                code: "portable-event/publish-result".into(),
                message,
            })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-waterfall") {
            let output = generated_lookup_event::lookup::waterfall(
                ctx,
                "wasm".into(),
                |value| Ok(format!("wasm-tail:{value}")),
            )
            .map_err(|error| GuestError {
                code: "portable-event/waterfall".into(),
                message: format!("{error:?}"),
            })?;
            let packet = ValuePacket {
                root: 0,
                nodes: vec![ValueNode::Text(output)],
                resources: vec![],
            };
            cordis::plugin::service::provide(ctx, 11, &packet).map_err(|message| GuestError {
                code: "portable-event/publish-waterfall".into(),
                message,
            })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-waterfall-next-already-used") {
            let output = generated_lookup_event::lookup::waterfall(
                ctx,
                "double-next".into(),
                |value| Ok(format!("wasm-tail:{value}")),
            )
            .map_err(portable_event_callback_error)?;
            if !output.ends_with(":second=AlreadyUsed")
                && !output.ends_with(":second=nextAlreadyUsed")
            {
                return Err(GuestError {
                    code: "portable-event/next-already-used-not-preserved".into(),
                    message: output,
                });
            }
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if matches!(command.as_str(),
            "portable-event-waterfall-listener-failure"
                | "portable-event-waterfall-listener-codec"
                | "portable-event-waterfall-listener-panic")) {
            let input = match config.nodes.first() {
                Some(ValueNode::Text(command)) if command.ends_with("codec") => "matrix-codec",
                Some(ValueNode::Text(command)) if command.ends_with("panic") => "matrix-panic",
                _ => "matrix-failure",
            };
            let error = generated_lookup_event::lookup::waterfall(
                ctx,
                input.into(),
                |value| Ok(format!("wasm-tail:{value}")),
            )
            .expect_err("Around provider failure must cross the generated adapter");
            match error {
                cordis::plugin::portable_event::Error::InvocationFailure(failure) => {
                    failure
                        .occurrence
                        .map(cordis::plugin::portable_event::consume_invocation_receipt)
                        .ok_or_else(|| GuestError {
                            code: "portable-event/missing-waterfall-receipt".into(),
                            message: "Around failure did not retain its exact listener receipt".into(),
                        })?;
                    let complete = match failure.kind {
                        cordis::plugin::portable_event::InvocationKind::ReturnedError => {
                            failure.code.is_some() && failure.message.is_some()
                        }
                        cordis::plugin::portable_event::InvocationKind::Panic => {
                            failure.code.is_none() && failure.message.is_none()
                        }
                    } && !failure.diagnostic.is_empty();
                    if !complete {
                        return Err(GuestError {
                            code: "portable-event/incomplete-waterfall-failure".into(),
                            message: "Around failure lost structured invocation fields".into(),
                        });
                    }
                }
                other => {
                    return Err(GuestError {
                        code: "portable-event/unexpected-waterfall-error".into(),
                        message: format!("{other:?}"),
                    });
                }
            };
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-waterfall-failure") {
            generated_lookup_event::lookup::waterfall(ctx, "wasm".into(), |_| {
                Err(cordis::plugin::portable_event::Error::CodecFailure(
                    cordis::plugin::portable_event::CodecFailure {
                        code: "fixture/wasm-tail".into(),
                        message: "generated Wasm tail refusal".into(),
                    },
                ))
            })
            .map_err(portable_event_callback_error)?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-waterfall-trap") {
            let _ = generated_lookup_event::lookup::waterfall(ctx, "wasm".into(), |_| {
                panic!("generated Wasm tail trap")
            });
        }
        let event_registration = if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-observer") {
            Some(generated_lookup_event::lookup::on_observer(ctx, 16)
                .map_err(portable_event_callback_error)?)
        } else if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-mapper") {
            Some(generated_lookup_event::lookup::on_mapper(ctx, 17)
                .map_err(portable_event_callback_error)?)
        } else if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-provide") {
            Some(generated_lookup_event::lookup::on_query(ctx, 6)
                .map_err(portable_event_callback_error)?)
        } else if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if matches!(command.as_str(), "portable-event-around" | "portable-event-around-controlled" | "portable-event-around-retained")) {
            Some(generated_lookup_event::lookup::on_around(ctx, 10)
                .map_err(portable_event_callback_error)?)
        } else {
            None
        };
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-query-mismatch") {
            let error = generated_lookup_event::incompatible_lookup::query(
                ctx,
                "from-wasm-event".into(),
            )
            .expect_err("incompatible generated Event contract must be refused");
            let text = match error {
                cordis::plugin::portable_event::Error::ContractMismatch(event) => {
                    format!("contract-mismatch:{event}")
                }
                other => {
                    return Err(GuestError {
                        code: "portable-event/unexpected-error".into(),
                        message: format!("{other:?}"),
                    });
                }
            };
            let packet = ValuePacket {
                root: 0,
                nodes: vec![ValueNode::Text(text)],
                resources: vec![],
            };
            cordis::plugin::service::provide(ctx, 11, &packet).map_err(|message| GuestError {
                code: "portable-event/publish-mismatch".into(),
                message,
            })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-query-domain") {
            let error = generated_lookup_event::lookup::query(ctx, "domain-wasm".into())
                .expect_err("native listener domain failure must cross the generated adapter");
            let (kind, diagnostic, code, message, receipt) = match error {
                cordis::plugin::portable_event::Error::InvocationFailure(failure) => {
                    let receipt = failure
                        .occurrence
                        .map(cordis::plugin::portable_event::consume_invocation_receipt)
                        .unwrap_or_default();
                    (
                        match failure.kind {
                            cordis::plugin::portable_event::InvocationKind::ReturnedError => "returned-error",
                            cordis::plugin::portable_event::InvocationKind::Panic => "panic",
                        }.to_owned(),
                        failure.diagnostic,
                        failure.code.unwrap_or_default(),
                        failure.message.unwrap_or_default(),
                        receipt,
                    )
                }
                other => {
                    return Err(GuestError {
                        code: "portable-event/unexpected-domain-error".into(),
                        message: format!("{other:?}"),
                    });
                }
            };
            let packet = ValuePacket {
                root: 0,
                nodes: vec![
                    ValueNode::Fields(vec![
                        ("kind".into(), 1),
                        ("diagnostic".into(), 2),
                        ("code".into(), 3),
                        ("message".into(), 4),
                        ("receipt".into(), 5),
                    ]),
                    ValueNode::Text(kind),
                    ValueNode::Text(diagnostic),
                    ValueNode::Text(code),
                    ValueNode::Text(message),
                    ValueNode::Unsigned(receipt.into()),
                ],
                resources: vec![],
            };
            cordis::plugin::service::provide(ctx, 11, &packet).map_err(|message| GuestError {
                code: "portable-event/publish-domain".into(),
                message,
            })?;
        }
        if matches!(config.nodes.first(), Some(ValueNode::Text(command)) if command == "portable-event-query-invalid-output") {
            let error = generated_lookup_event::lookup::query(ctx, "raw-invalid-output".into())
                .expect_err("forbidden output must be rejected by the generated Wasm codec");
            let text = match error {
                cordis::plugin::portable_event::Error::CodecFailure(failure) => {
                    format!("codec:{}:{}", failure.code, failure.message)
                }
                other => {
                    return Err(GuestError {
                        code: "portable-event/unexpected-codec-error".into(),
                        message: format!("{other:?}"),
                    });
                }
            };
            let packet = ValuePacket {
                root: 0,
                nodes: vec![ValueNode::Text(text)],
                resources: vec![],
            };
            cordis::plugin::service::provide(ctx, 11, &packet).map_err(|message| GuestError {
                code: "portable-event/publish-codec".into(),
                message,
            })?;
        }
        let command = match config.nodes.first() {
            Some(ValueNode::Text(command)) => Some(command.clone()),
            _ => None,
        };
        let matrix_source_identity = match config.nodes.get(1) {
            Some(ValueNode::Text(identity)) => identity.clone(),
            _ => command.clone().unwrap_or_else(|| "unidentified-wasm-source".into()),
        };
        Ok(PluginInstance::new(Instance {
            context,
            command,
            matrix_source_identity,
            matrix_callback_entries: RefCell::new(Vec::new()),
            portable: RefCell::new(portable),
            capability_owner: RefCell::new(capability_owner),
            capability_service: RefCell::new(capability_service),
            capability_service_secondary: RefCell::new(capability_service_secondary),
            capability_borrow_owner: RefCell::new(capability_borrow_owner),
            capability_reference: RefCell::new(capability_reference),
            capability_operation: RefCell::new(None),
            matrix_callback_receipt: RefCell::new(None),
            capability_restart_probe: Cell::new(0),
            capability_sender: RefCell::new(None),
            capability_receiver: RefCell::new(None),
            capability_receiver_secondary: RefCell::new(None),
            stream_credit_granted: Cell::new(0),
            event_registration: RefCell::new(event_registration),
        }))
    }
}

export!(Component);
