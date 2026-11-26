//! OpenTelemetry wiring: spans, metrics and log events over OTLP.
//!
//! Configured entirely from the environment, and absent by default. With no
//! `OTEL_EXPORTER_OTLP_ENDPOINT` this installs exactly the subscriber the
//! bridge had before any of this existed -- `tracing_subscriber::fmt` with an
//! env filter -- and builds no exporter, no batch processor and no background
//! task at all.
//!
//! That matters more here than it would in a server. This process is two
//! `loop`s with a sleep in them and nothing else; it has no request to fail
//! and no user to notice. An exporter pointed at a collector that is not
//! there would retry on its own timer forever, in a process whose entire job
//! is to be quiet between passes, and the symptom would be a log full of
//! export failures with the actual sync working perfectly.
//!
//! The crate versions, the async-runtime processors and the
//! `OTEL_SERVICE_NAME` handling all match caldav-rs and notion-caldav-saas on
//! purpose: all three export into the same Alloy collector in `k8s-monitor`
//! and get read on the same Grafana.

use std::env;
use std::time::Duration;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// What the resource is called when `OTEL_SERVICE_NAME` says nothing.
const DEFAULT_SERVICE_NAME: &str = "notion-bridge";

/// Holds the providers for the process lifetime; `Drop` flushes whatever is
/// still queued. The bridge does catch `ctrl_c` and return from `main`, so
/// unlike most of this family of guards it genuinely runs on the normal exit
/// path -- a SIGKILL still skips it and loses the last interval.
pub struct OtelGuard {
    tracer_provider: opentelemetry_sdk::trace::SdkTracerProvider,
    logger_provider: opentelemetry_sdk::logs::SdkLoggerProvider,
    meter_provider: opentelemetry_sdk::metrics::SdkMeterProvider,
}

impl Drop for OtelGuard {
    fn drop(&mut self) {
        // `eprintln!` rather than `tracing`: the subscriber this guard feeds
        // is being torn down around it, so a log line here can land nowhere.
        if let Err(e) = self.tracer_provider.shutdown() {
            eprintln!("failed to shut down OTel tracer provider: {e}");
        }
        if let Err(e) = self.meter_provider.shutdown() {
            eprintln!("failed to shut down OTel meter provider: {e}");
        }
        if let Err(e) = self.logger_provider.shutdown() {
            eprintln!("failed to shut down OTel logger provider: {e}");
        }
    }
}

fn env_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,sqlx=warn".into())
}

/// Installs the subscriber, and the OTLP pipeline when one is configured.
///
/// Returns `None` when there is no endpoint, which is also the signal that
/// nothing needs flushing on the way out.
pub fn init() -> Option<OtelGuard> {
    // Both spellings, because the SDK honours both and a deployment that set
    // only the traces-specific one would otherwise get a stdout-only bridge
    // with no hint as to why.
    let configured = env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .or_else(|| env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").ok())
        .filter(|s| !s.trim().is_empty());

    let Some(endpoint) = configured else {
        tracing_subscriber::registry()
            .with(env_filter())
            .with(tracing_subscriber::fmt::layer())
            .init();
        tracing::info!(
            "OTEL_EXPORTER_OTLP_ENDPOINT is not set; spans, metrics and logs stay on stdout"
        );
        return None;
    };

    let service_name =
        env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| DEFAULT_SERVICE_NAME.to_string());
    let resource = opentelemetry_sdk::Resource::builder()
        .with_service_name(service_name.clone())
        .build();

    // The async-runtime variants, not the defaults. The default batch
    // processor spawns a plain `std::thread` with no Tokio reactor on it, and
    // the reqwest client underneath the OTLP exporter panics with "there is
    // no reactor running" the first time it tries to do I/O from there.
    let span_exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()
        .expect("OTLP span exporter");
    let span_processor =
        opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor::builder(
            span_exporter,
            opentelemetry_sdk::runtime::Tokio,
        )
        .build();
    let tracer_provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_sampler(sampler_from_env())
        .with_span_processor(span_processor)
        .with_resource(resource.clone())
        .build();
    let tracer = tracer_provider.tracer(DEFAULT_SERVICE_NAME);

    let log_exporter = opentelemetry_otlp::LogExporter::builder()
        .with_http()
        .build()
        .expect("OTLP log exporter");
    let log_processor =
        opentelemetry_sdk::logs::log_processor_with_async_runtime::BatchLogProcessor::builder(
            log_exporter,
            opentelemetry_sdk::runtime::Tokio,
        )
        .build();
    let logger_provider = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
        .with_log_processor(log_processor)
        .with_resource(resource.clone())
        .build();

    let metric_exporter = opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .build()
        .expect("OTLP metric exporter");
    let metric_reader =
        opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader::builder(
            metric_exporter,
            opentelemetry_sdk::runtime::Tokio,
        )
        .with_interval(export_interval())
        .build();
    let meter_provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
        .with_reader(metric_reader)
        .with_resource(resource)
        .build();
    // Installed globally so `crate::metrics` can reach it from the two loops
    // and the two clients without a `Meter` threaded through every one of
    // them -- the clients in particular are behind traits that the tests
    // implement, and adding a meter to those traits would make the fakes
    // carry telemetry they have no use for.
    opentelemetry::global::set_meter_provider(meter_provider.clone());

    let otel_log_layer = OpenTelemetryTracingBridge::new(&logger_provider);

    tracing_subscriber::registry()
        .with(env_filter())
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_opentelemetry::layer().with_tracer(tracer))
        .with(otel_log_layer)
        .init();

    tracing::info!(
        %endpoint,
        service.name = %service_name,
        "OTLP export is on: spans, metrics and log events"
    );

    Some(OtelGuard {
        tracer_provider,
        logger_provider,
        meter_provider,
    })
}

/// `OTEL_METRIC_EXPORT_INTERVAL`, in milliseconds, per the OTel environment
/// specification. The SDK default is 60s; 15s is what the dashboards in this
/// cluster already assume.
fn export_interval() -> Duration {
    env::var("OTEL_METRIC_EXPORT_INTERVAL")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(15))
}

/// `OTEL_TRACES_SAMPLER` / `OTEL_TRACES_SAMPLER_ARG`, per the OTel
/// environment specification.
///
/// Built explicitly rather than left to the SDK: `SdkTracerProvider` does not
/// read these variables on its own, so a deployment that set
/// `OTEL_TRACES_SAMPLER=traceidratio` would be head-sampling it asked for,
/// did not receive, and had no way to notice. An unrecognised value falls
/// back to the default rather than refusing to start.
fn sampler_from_env() -> opentelemetry_sdk::trace::Sampler {
    use opentelemetry_sdk::trace::Sampler;

    let ratio = || {
        env::var("OTEL_TRACES_SAMPLER_ARG")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|r| (0.0..=1.0).contains(r))
            .unwrap_or(1.0)
    };

    match env::var("OTEL_TRACES_SAMPLER")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "always_on" => Sampler::AlwaysOn,
        "always_off" => Sampler::AlwaysOff,
        "traceidratio" => Sampler::TraceIdRatioBased(ratio()),
        "parentbased_always_off" => Sampler::ParentBased(Box::new(Sampler::AlwaysOff)),
        "parentbased_traceidratio" => {
            Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio())))
        }
        // "", "parentbased_always_on", or anything unrecognised.
        _ => Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
    }
}
