//! Datadog wants `exception` span events with type, message and stacktrace for Error Tracking,
//! and `dd.trace_id` / `dd.span_id` in JSON logs to link logs and traces.

use opentelemetry::{
    Context, KeyValue,
    trace::{SpanContext, TraceContextExt as _},
};
use std::{
    fmt::{self, Write as _},
    sync::OnceLock,
};
use tracing::{Dispatch, Event, Level, Subscriber, dispatcher::WeakDispatch, field::Field};
use tracing_subscriber::{
    fmt::{
        FmtContext, FormatEvent, FormatFields,
        format::{Format, Json, Writer},
    },
    layer,
    registry::{LookupSpan, Scope},
};

/// `dispatcher::get_default` returns a no-op dispatcher inside subscriber callbacks,
/// so `ExceptionLayer` keeps the real one here.
static DISPATCH: OnceLock<WeakDispatch> = OnceLock::new();

/// The nearest span in the scope the OTel layer exported, skipping spans it filtered out.
fn exported_otel_context<'a, R: LookupSpan<'a>>(scope: Option<Scope<'a, R>>) -> Option<Context> {
    let dispatch = DISPATCH.get()?.upgrade()?;
    scope?.find_map(|span| {
        tracing_opentelemetry::get_otel_context(&span.id(), &dispatch).filter(|cx| {
            let span = cx.span();
            span.span_context().is_valid() && span.span_context().is_sampled()
        })
    })
}

/// Adds an OTel `exception` event to the current span for every `ERROR` log.
/// Also required for `DatadogJson` to find the trace IDs.
pub(crate) struct ExceptionLayer;

impl<S: Subscriber + for<'a> LookupSpan<'a>> layer::Layer<S> for ExceptionLayer {
    fn on_register_dispatch(&self, dispatch: &Dispatch) {
        let _ = DISPATCH.set(dispatch.downgrade());
    }

    fn on_event(&self, event: &Event<'_>, ctx: layer::Context<'_, S>) {
        let md = event.metadata();
        if *md.level() != Level::ERROR {
            return;
        }
        let Some(cx) = exported_otel_context(ctx.event_scope(event)) else {
            return;
        };

        let mut fields = ExceptionFields::default();
        event.record(&mut fields);
        // No real backtrace here: the error fields (anyhow's `{:?}` includes the cause chain
        // and its backtrace if captured) plus the call site.
        let _ = write!(
            fields.details,
            "at {}:{}",
            md.file().unwrap_or("<unknown>"),
            md.line().unwrap_or(0)
        );

        cx.span().add_event(
            "exception",
            vec![
                KeyValue::new("exception.type", md.target()),
                KeyValue::new("exception.message", fields.message),
                KeyValue::new("exception.stacktrace", fields.details),
            ],
        );
    }
}

#[derive(Default)]
struct ExceptionFields {
    message: String,
    details: String,
}

impl tracing::field::Visit for ExceptionFields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            let _ = writeln!(self.details, "{} = {value:?}", field.name());
        }
    }
}

/// JSON log format with Datadog's trace & span IDs added.
pub(crate) struct DatadogJson(pub(crate) Format<Json>);

impl<S, N> FormatEvent<S, N> for DatadogJson
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let Some(cx) = exported_otel_context(ctx.event_scope()) else {
            return self.0.format_event(ctx, writer, event);
        };

        let mut line = String::new();
        self.0.format_event(ctx, Writer::new(&mut line), event)?;
        let object = line
            .trim_end()
            .strip_suffix('}')
            .expect("JSON formatter always writes an object");
        writeln!(writer, "{object},{}}}", dd_ids(cx.span().span_context()))
    }
}

/// Datadog uses the low 64 bits of the IDs, as decimal strings.
fn dd_ids(sc: &SpanContext) -> String {
    let trace_id = u128::from_be_bytes(sc.trace_id().to_bytes()) as u64;
    let span_id = u64::from_be_bytes(sc.span_id().to_bytes());
    format!(r#""dd":{{"trace_id":"{trace_id}","span_id":"{span_id}"}}"#)
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::{SpanId, TraceFlags, TraceId, TraceState};

    #[test]
    fn dd_ids_use_low_64_bits_in_decimal() {
        let sc = SpanContext::new(
            TraceId::from_hex("0000000000000001000000000000002a").unwrap(),
            SpanId::from_hex("00000000000000ff").unwrap(),
            TraceFlags::SAMPLED,
            false,
            TraceState::default(),
        );
        assert_eq!(dd_ids(&sc), r#""dd":{"trace_id":"42","span_id":"255"}"#);
    }

    #[derive(Clone, Default)]
    struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Buf {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(data)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn error_log_gets_dd_ids_and_exception_event() {
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
        use tracing_subscriber::{filter::LevelFilter, prelude::*};

        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let buf = Buf::default();
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_opentelemetry::layer()
                    .with_tracer(provider.tracer("test"))
                    .with_filter(LevelFilter::INFO)
                    .and_then(ExceptionLayer),
            )
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .event_format(DatadogJson(tracing_subscriber::fmt::format().json()))
                    .with_writer({
                        let buf = buf.clone();
                        move || buf.clone()
                    }),
            );

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("outside any span");
            let _outer = tracing::info_span!("outer").entered();
            // debug spans are filtered out of OTel, the IDs come from `outer`
            let _inner = tracing::debug_span!("inner").entered();
            tracing::error!(err = "boom", "it failed");
        });

        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<serde_json::Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(lines[0].get("dd").is_none());
        assert_eq!(lines[1]["fields"]["message"], "it failed");

        let spans = exporter.get_finished_spans().unwrap();
        let outer = spans.iter().find(|s| s.name == "outer").unwrap();
        let sc = &outer.span_context;
        assert_eq!(
            lines[1]["dd"]["trace_id"],
            (u128::from_be_bytes(sc.trace_id().to_bytes()) as u64).to_string()
        );
        assert_eq!(
            lines[1]["dd"]["span_id"],
            u64::from_be_bytes(sc.span_id().to_bytes()).to_string()
        );

        let exception = outer.events.iter().find(|e| e.name == "exception").unwrap();
        let attr = |k: &str| {
            exception
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == k)
                .unwrap()
                .value
                .to_string()
        };
        assert_eq!(attr("exception.type"), module_path!());
        assert_eq!(attr("exception.message"), "it failed");
        assert!(attr("exception.stacktrace").starts_with("err = \"boom\"\nat "));
    }
}
