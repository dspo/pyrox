//! 链路追踪：基于 tracing 与 OpenTelemetry。
//!
//! 对外只提供三个能力：初始化导出器、从入站请求提取父上下文、向出站请求注入当前上下文。
//! span 的创建用 `tracing::span!` 完成，业务代码不需要直接接触 opentelemetry 的类型。

use opentelemetry::global;
use opentelemetry::propagation::{Extractor, Injector, TextMapCompositePropagator};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// 初始化全局导出器。`service_name` 会出现在每个 span 的资源属性中。
/// 目前导出到标准输出，便于开发时查看；接入 OTLP 导出器在后续提供。
pub fn init(service_name: &str) -> Result<(), String> {
    let resource = Resource::builder().with_service_name(service_name.to_string()).build();

    let provider = stdout_provider(resource);

    global::set_tracer_provider(provider.clone());
    global::set_text_map_propagator(TextMapCompositePropagator::new(vec![
        Box::new(TraceContextPropagator::new()),
    ]));

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let fmt = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
    // span 默认不导出：opentelemetry_stdout 的 JSON 会混进 stdout，与业务日志混在一起。
    // 需要在本地看 span 时设置 PYROX_OTEL_STDOUT=1；接入 OTLP 导出器后改为按 OTEL_EXPORTER_OTLP_ENDPOINT 开启。
    if std::env::var_os("PYROX_OTEL_STDOUT").is_some() {
        tracing_subscriber::registry()
            .with(filter)
            .with(fmt)
            .with(OpenTelemetryLayer::new(provider.tracer("pyrox")))
            .init();
    } else {
        tracing_subscriber::registry().with(filter).with(fmt).init();
    }
    Ok(())
}

fn stdout_provider(resource: Resource) -> SdkTracerProvider {
    let exporter = opentelemetry_stdout::SpanExporter::default();
    SdkTracerProvider::builder()
        .with_resource(resource)
        .with_simple_exporter(exporter)
        .build()
}

/// 把当前 tracing span 的上下文以 W3C `traceparent` 的形式写入请求头。
pub fn inject(headers: &mut hyper::http::HeaderMap) {
    let mut injector = HeaderInjector { headers };
    global::get_text_map_propagator(|p| p.inject(&mut injector));
}

/// 读取入站请求头中的 `traceparent`，返回对应的上下文。
/// 之后用 `tracing::span!(parent: ctx)` 创建的 span 就会成为它的子 span。
pub fn extract(headers: &hyper::http::HeaderMap) -> opentelemetry::Context {
    let extractor = HeaderExtractor { headers };
    global::get_text_map_propagator(|p| p.extract(&extractor))
}

struct HeaderInjector<'a> {
    headers: &'a mut hyper::http::HeaderMap,
}

impl Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(name), Ok(val)) = (
            hyper::http::HeaderName::from_bytes(key.as_bytes()),
            hyper::http::HeaderValue::from_str(&value),
        ) {
            self.headers.insert(name, val);
        }
    }
}

struct HeaderExtractor<'a> {
    headers: &'a hyper::http::HeaderMap,
}

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.headers.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.headers.keys().map(|k| k.as_str()).collect()
    }
}

/// 生成当前 span 的 W3C `traceparent` 字符串，用于传给 Python 等不共享 tracing 上下文的代码。
pub fn current_traceparent() -> Option<String> {
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    let span = tracing::Span::current();
    let ctx = span.context();
    let mut carrier: Vec<(String, String)> = Vec::new();
    struct VecInjector<'a>(&'a mut Vec<(String, String)>);
    impl Injector for VecInjector<'_> {
        fn set(&mut self, key: &str, value: String) {
            self.0.push((key.to_string(), value));
        }
    }
    let mut injector = VecInjector(&mut carrier);
    global::get_text_map_propagator(|p| p.inject_context(&ctx, &mut injector));
    carrier.into_iter().find(|(k, _)| k == "traceparent").map(|(_, v)| v)
}
