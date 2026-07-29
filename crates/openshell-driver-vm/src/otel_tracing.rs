// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! OpenTelemetry trace exporting.

use http::{HeaderMap, Request};
use openshell_otel::{OtlpTraceConfig, SdkTracerProvider, ServiceName, SetupError};
use opentelemetry::propagation::{Extractor, TextMapPropagator};
use opentelemetry::trace::TraceContextExt as _;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use tower_http::classify::GrpcFailureClass;
use tower_http::trace::{GrpcMakeClassifier, MakeSpan, OnFailure, TraceLayer};
use tracing::{Span, Subscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::registry::LookupSpan;

const SERVICE_NAME: &str = "openshell-driver-vm";
const INSTRUMENTATION_SCOPE: &str = "openshell-driver-vm";
const COMPUTE_DRIVER_SERVICE: &str = "openshell.compute.v1.ComputeDriver";

/// Trace every inbound compute-driver RPC at the tonic service boundary.
pub fn compute_driver_rpc_layer()
-> TraceLayer<GrpcMakeClassifier, ComputeDriverRpcSpan, (), (), (), (), RecordGrpcFailure> {
    TraceLayer::new_for_grpc()
        .make_span_with(ComputeDriverRpcSpan)
        .on_request(())
        .on_response(())
        .on_body_chunk(())
        .on_eos(())
        .on_failure(RecordGrpcFailure)
}

/// Creates the server span for an inbound compute-driver request.
#[derive(Debug, Clone, Copy)]
pub struct ComputeDriverRpcSpan;

impl<B> MakeSpan<B> for ComputeDriverRpcSpan {
    fn make_span(&mut self, request: &Request<B>) -> Span {
        let (operation, method) = compute_driver_rpc_operation(request.uri().path());
        let span = tracing::info_span!(
            "driver_rpc",
            otel.name = operation,
            otel.kind = "server",
            otel.status_code = tracing::field::Empty,
            rpc.system = "grpc",
            rpc.service = COMPUTE_DRIVER_SERVICE,
            rpc.method = method,
            rpc.grpc.status_code = tracing::field::Empty,
        );
        let parent = TraceContextPropagator::new().extract_with_context(
            &opentelemetry::Context::new(),
            &HeaderExtractor(request.headers()),
        );
        if parent.span().span_context().is_valid() {
            let _ = span.set_parent(parent);
        }
        span
    }
}

fn compute_driver_rpc_operation(path: &str) -> (&'static str, &'static str) {
    match path.rsplit('/').next() {
        Some("GetCapabilities") => ("driver.get_capabilities", "get_capabilities"),
        Some("ValidateSandboxCreate") => {
            ("driver.validate_sandbox_create", "validate_sandbox_create")
        }
        Some("CreateSandbox") => ("driver.create_sandbox", "create_sandbox"),
        Some("GetSandbox") => ("driver.get_sandbox", "get_sandbox"),
        Some("ListSandboxes") => ("driver.list_sandboxes", "list_sandboxes"),
        Some("StopSandbox") => ("driver.stop_sandbox", "stop_sandbox"),
        Some("DeleteSandbox") => ("driver.delete_sandbox", "delete_sandbox"),
        Some("WatchSandboxes") => ("driver.watch_sandboxes", "watch_sandboxes"),
        _ => ("driver.unknown", "unknown"),
    }
}

struct HeaderExtractor<'a>(&'a HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(http::HeaderName::as_str).collect()
    }
}

/// Records a non-OK gRPC outcome on the request span.
#[derive(Debug, Clone, Copy)]
pub struct RecordGrpcFailure;

impl OnFailure<GrpcFailureClass> for RecordGrpcFailure {
    fn on_failure(
        &mut self,
        failure: GrpcFailureClass,
        _latency: std::time::Duration,
        span: &Span,
    ) {
        span.record("otel.status_code", "ERROR");
        if let GrpcFailureClass::Code(code) = failure {
            span.record("rpc.grpc.status_code", code.get());
        }
    }
}

/// Build a tracer provider for the configured OTLP/gRPC endpoint.
#[must_use]
pub fn provider_for(endpoint: Option<&str>) -> (Option<SdkTracerProvider>, Option<SetupError>) {
    openshell_otel::provider_for(endpoint.map(|endpoint| OtlpTraceConfig {
        endpoint,
        service_name: ServiceName::Fixed(SERVICE_NAME),
        service_version: Some(openshell_core::VERSION),
        resource_attributes: Vec::new(),
    }))
}

/// Build the tracing layer that exports VM-driver spans.
pub fn layer<S>(provider: &SdkTracerProvider) -> openshell_otel::OtlpLayer<S>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    openshell_otel::layer(provider, INSTRUMENTATION_SCOPE)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use opentelemetry_proto::tonic::collector::trace::v1::{
        ExportTraceServiceRequest, ExportTraceServiceResponse,
        trace_service_server::{TraceService, TraceServiceServer},
    };
    use opentelemetry_proto::tonic::trace::v1::Span;
    use tracing_subscriber::layer::SubscriberExt as _;

    #[derive(Default)]
    struct Received {
        spans: Vec<Span>,
        service_names: Vec<String>,
    }

    #[derive(Clone)]
    struct Collector {
        received: Arc<Mutex<Received>>,
    }

    #[tonic::async_trait]
    impl TraceService for Collector {
        async fn export(
            &self,
            request: tonic::Request<ExportTraceServiceRequest>,
        ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
            let mut received = self.received.lock().unwrap();
            for resource_span in request.into_inner().resource_spans {
                if let Some(resource) = resource_span.resource {
                    received.service_names.extend(
                        resource
                            .attributes
                            .into_iter()
                            .filter(|attribute| attribute.key == "service.name")
                            .filter_map(|attribute| attribute.value)
                            .filter_map(|value| value.value)
                            .filter_map(|value| match value {
                                opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(value) => Some(value),
                                _ => None,
                            }),
                    );
                }
                for scope_span in resource_span.scope_spans {
                    received.spans.extend(scope_span.spans);
                }
            }
            Ok(tonic::Response::new(ExportTraceServiceResponse::default()))
        }
    }

    #[test]
    fn compute_driver_rpc_names_are_explicitly_mapped_and_schema_bounded() {
        let list_sandboxes: (&'static str, &'static str) = super::compute_driver_rpc_operation(
            "/openshell.compute.v1.ComputeDriver/ListSandboxes",
        );
        assert_eq!(list_sandboxes, ("driver.list_sandboxes", "list_sandboxes"));
        assert_eq!(
            super::compute_driver_rpc_operation(
                "/openshell.compute.v1.ComputeDriver/AttackerControlled12345"
            ),
            ("driver.unknown", "unknown"),
            "paths absent from the protobuf schema must not create span names"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn vm_driver_spans_reach_otlp_collector_with_distinct_service_name() {
        let received = Arc::new(Mutex::new(Received::default()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let collector = Collector {
            received: Arc::clone(&received),
        };
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(TraceServiceServer::new(collector))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });

        let (provider, error) = super::provider_for(Some(&format!("http://{address}")));
        assert!(error.is_none(), "valid OTLP endpoint should configure");
        let provider = provider.expect("provider");
        let subscriber = tracing_subscriber::registry().with(super::layer(&provider));
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("vm.provision", sandbox.id = "sb-otlp");
            drop(span.enter());
            drop(span);
        });
        provider.force_flush().unwrap();

        for _ in 0..100 {
            if !received.lock().unwrap().spans.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let received = received.lock().unwrap();
        received
            .spans
            .iter()
            .find(|span| span.name == "vm.provision")
            .expect("VM span should reach collector");
        assert!(
            received
                .service_names
                .iter()
                .any(|name| name == "openshell-driver-vm"),
            "VM spans should use a distinct service name, got {:?}",
            received.service_names
        );
        provider.shutdown().ok();
    }
}
