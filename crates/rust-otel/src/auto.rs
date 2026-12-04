use color_eyre::Section;
use opentelemetry::{
	KeyValue,
	propagation::{TextMapCompositePropagator, TextMapPropagator},
	trace::TracerProvider as _,
};
use opentelemetry_otlp::{Protocol, WithExportConfig};
use opentelemetry_sdk::{
	Resource,
	error::OTelSdkError,
	logs::{BatchLogProcessor, LogProcessor, SdkLoggerProvider, SimpleLogProcessor},
	metrics::{SdkMeterProvider, Temporality},
	propagation::{BaggagePropagator, TraceContextPropagator},
	resource::{EnvResourceDetector, SdkProvidedResourceDetector, TelemetryResourceDetector},
	trace::SdkTracerProvider,
};
use opentelemetry_semantic_conventions::resource::SERVICE_INSTANCE_ID;
use std::{
	borrow::Cow,
	collections::HashSet,
	sync::{Arc, OnceLock},
	time::Duration,
};
use tracing::{Level, error, info, level_filters::LevelFilter, warn};
use tracing_subscriber::{
	EnvFilter, Layer, Registry, layer::SubscriberExt as _, registry::LookupSpan,
};

fn build_logfmt_layer<S>() -> impl Layer<S>
where
	S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
	tracing_logfmt::layer::<S>().with_filter(LevelFilter::from_level(Level::INFO))
}

fn self_logger() -> Arc<dyn tracing::Subscriber + Send + Sync> {
	static SELF_LOGGER: OnceLock<Arc<dyn tracing::Subscriber + Send + Sync>> = OnceLock::new();

	SELF_LOGGER
		.get_or_init(|| Arc::new(Registry::default().with(build_logfmt_layer())))
		.clone()
}

struct InvocationIdDetector;

impl opentelemetry_sdk::resource::ResourceDetector for InvocationIdDetector {
	fn detect(&self) -> Resource {
		let mut builder = Resource::builder_empty();

		if let Ok(invocation_id) = std::env::var("INVOCATION_ID") {
			builder = builder.with_attribute(KeyValue::new(SERVICE_INSTANCE_ID, invocation_id));
		}

		builder.build()
	}
}

fn install(builder: EngineBuilder) -> color_eyre::Result<Engine> {
	// Extra resource attributes
	let resource = {
		Resource::builder_empty()
			.with_detectors(&[
				Box::new(SdkProvidedResourceDetector),
				Box::new(TelemetryResourceDetector),
				Box::new(InvocationIdDetector),
				// From env can always override
				Box::new(EnvResourceDetector::new()),
			])
			.build()
	};

	// extract temporality
	let temporality = {
		builder
			.temporality
			.or_else(|| {
				match &*std::env::var("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE").ok()? {
					"delta" => Some(Temporality::Delta),
					"lowmemory" => Some(Temporality::LowMemory),
					"cumulative" => Some(Temporality::Cumulative),
					_ => None,
				}
			})
			.unwrap_or_default()
	};

	// Install context propagator
	{
		let propagator_names = match std::env::var("OTEL_PROPAGATORS") {
			Ok(value) => Cow::Owned(value),
			Err(std::env::VarError::NotPresent) => Cow::Borrowed("tracecontext,baggage"),
			Err(err) => return Err(err).note("while looking up 'OTEL_PROPAGATORS'"),
		};

		let propagator_names = propagator_names
			.split(',')
			.map(str::trim)
			.filter(|s| !s.is_empty());

		let mut seen = HashSet::with_capacity(4);
		let mut propagators: Vec<Box<dyn TextMapPropagator + Send + Sync>> = Vec::new();

		for propagator in propagator_names {
			if seen.contains(propagator) {
				continue;
			}
			seen.insert(propagator);

			match propagator {
				"tracecontext" => {
					propagators.push(Box::new(TraceContextPropagator::new()));
				}
				"baggage" => {
					propagators.push(Box::new(BaggagePropagator::new()));
				}
				_ => {
					eprintln!("warn: otel: unknown propagator: {:?}", propagator);
				}
			}
		}

		let propagator = TextMapCompositePropagator::new(propagators);

		opentelemetry::global::set_text_map_propagator(propagator);
	}

	// Should the Otel SDK be disabled
	let is_disabled = {
		let disabled = match std::env::var("OTEL_SDK_DISABLED") {
			Ok(value) => Cow::Owned(value),
			Err(std::env::VarError::NotPresent) => Cow::Borrowed("false"),
			Err(err) => {
				error!("invalid {}: {}", "OTEL_SDK_DISABLED", err);
				Cow::Borrowed("false")
			}
		};

		disabled == "true"
	};

	#[derive(Debug, Clone, Copy, PartialEq, Eq)]
	enum Exporter {
		Otlp,
		Console,
	}

	fn determine_otel_exporter(
		component_var: &'static str,
		component_name: &'static str,
	) -> Option<Exporter> {
		let component_exporter = match std::env::var(component_var) {
			Ok(value) => Some(value),
			Err(std::env::VarError::NotPresent) => None,
			Err(err) => {
				error!(
					"invalid {}: {} (disabled {})",
					component_var, err, component_name
				);
				return None;
			}
		};

		match component_exporter.as_deref() {
			None => Some(Exporter::Otlp),

			Some("otlp") => Some(Exporter::Otlp),
			Some("console") => Some(Exporter::Console),
			Some("none") => None,
			Some(unknown) => {
				tracing::warn!(
					"unknown {}: {:?} (disabled {})",
					component_var,
					unknown,
					component_name
				);
				None
			}
		}
	}
	fn determine_otel_protocol(
		global_var: &'static str,
		component_var: &'static str,
		component_name: &'static str,
	) -> Option<Protocol> {
		let component_protocol = match std::env::var(component_var) {
			Ok(value) => Some(value),
			Err(std::env::VarError::NotPresent) => None,
			Err(err) => {
				error!(
					"invalid {}: {} (disabled {})",
					component_var, err, component_name
				);
				return None;
			}
		};
		let global_protocol = match std::env::var(global_var) {
			Ok(value) => Some(value),
			Err(std::env::VarError::NotPresent) => None,
			Err(err) => {
				error!(
					"invalid {}: {} (disabled {})",
					global_var, err, component_name
				);
				return None;
			}
		};

		match (component_protocol.as_deref(), global_protocol.as_deref()) {
			(None, None) => Some(opentelemetry_otlp::Protocol::HttpBinary),

			(Some("http/protobuf"), _) => Some(opentelemetry_otlp::Protocol::HttpBinary),
			(Some("http/json"), _) => Some(opentelemetry_otlp::Protocol::HttpJson),
			(Some("grpc"), _) => Some(opentelemetry_otlp::Protocol::Grpc),
			(Some(unknown), _) => {
				tracing::warn!(
					"unknown {}: {:?} (disabled {})",
					component_var,
					unknown,
					component_name
				);
				None
			}

			(None, Some("http/protobuf")) => Some(opentelemetry_otlp::Protocol::HttpBinary),
			(None, Some("http/json")) => Some(opentelemetry_otlp::Protocol::HttpJson),
			(None, Some("grpc")) => Some(opentelemetry_otlp::Protocol::Grpc),
			(None, Some(unknown)) => {
				tracing::warn!(
					"unknown {}: {:?} (disabled {})",
					global_var,
					unknown,
					component_name
				);
				None
			}
		}
	}

	let trace_provider = 'provider: {
		if is_disabled {
			break 'provider None;
		}

		let exporter = determine_otel_exporter("OTEL_TRACES_EXPORTER", "traces");
		let Some(exporter) = exporter else {
			break 'provider None;
		};

		let builder = SdkTracerProvider::builder();

		let builder = match exporter {
			Exporter::Otlp => {
				let protocol = determine_otel_protocol(
					"OTEL_EXPORTER_OTLP_PROTOCOL",
					"OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
					"traces",
				);
				let Some(protocol) = protocol else {
					break 'provider None;
				};

				let exporter = match protocol {
					Protocol::HttpBinary => opentelemetry_otlp::SpanExporter::builder()
						.with_http()
						.with_protocol(opentelemetry_otlp::Protocol::HttpBinary)
						.build()?,
					Protocol::HttpJson => opentelemetry_otlp::SpanExporter::builder()
						.with_http()
						.with_protocol(opentelemetry_otlp::Protocol::HttpJson)
						.build()?,
					Protocol::Grpc => opentelemetry_otlp::SpanExporter::builder()
						.with_tonic()
						.with_protocol(opentelemetry_otlp::Protocol::Grpc)
						.build()?,
					_ => break 'provider None,
				};

				builder.with_batch_exporter(exporter)
			}
			Exporter::Console => {
				let exporter = opentelemetry_stdout::SpanExporter::default();
				builder.with_simple_exporter(exporter)
			}
		};

		let trace_sampler = {
			let sampler = match std::env::var("OTEL_TRACES_SAMPLER") {
				Ok(value) => Cow::Owned(value),
				Err(std::env::VarError::NotPresent) => Cow::Borrowed("parentbased_always_on"),
				Err(err) => {
					return Err(err).note("while looking up 'OTEL_TRACES_SAMPLER'");
				}
			};

			match &*sampler {
				// AlwaysOnSampler
				"always_on" => opentelemetry_sdk::trace::Sampler::AlwaysOn,
				// AlwaysOffSampler
				"always_off" => opentelemetry_sdk::trace::Sampler::AlwaysOff,
				// TraceIdRatioBased
				"traceidratio" => {
					let ratio = match std::env::var(" OTEL_TRACES_SAMPLER_ARG") {
						Ok(value) => Cow::Owned(value),
						Err(std::env::VarError::NotPresent) => Cow::Borrowed("1.0"),
						Err(err) => {
							return Err(err).note("while looking up 'OTEL_TRACES_SAMPLER_ARG'");
						}
					};

					let ratio = ratio
						.parse()
						.note("while looking up ' OTEL_TRACES_SAMPLER_ARG'")?;

					opentelemetry_sdk::trace::Sampler::TraceIdRatioBased(ratio)
				}
				// ParentBased(root=AlwaysOnSampler)
				"parentbased_always_on" => opentelemetry_sdk::trace::Sampler::ParentBased(
					Box::new(opentelemetry_sdk::trace::Sampler::AlwaysOn),
				),
				// ParentBased(root=AlwaysOffSampler)
				"parentbased_always_off" => opentelemetry_sdk::trace::Sampler::ParentBased(
					Box::new(opentelemetry_sdk::trace::Sampler::AlwaysOff),
				),
				// ParentBased(root=TraceIdRatioBased)
				"parentbased_traceidratio" => {
					let ratio = match std::env::var(" OTEL_TRACES_SAMPLER_ARG") {
						Ok(value) => Cow::Owned(value),
						Err(std::env::VarError::NotPresent) => Cow::Borrowed("1.0"),
						Err(err) => {
							return Err(err).note("while looking up ' OTEL_TRACES_SAMPLER_ARG'");
						}
					};

					let ratio = ratio
						.parse()
						.note("while looking up ' OTEL_TRACES_SAMPLER_ARG'")?;

					opentelemetry_sdk::trace::Sampler::ParentBased(Box::new(
						opentelemetry_sdk::trace::Sampler::TraceIdRatioBased(ratio),
					))
				}
				unknown => {
					tracing::warn!("unknown OTEL_TRACES_SAMPLER: {:?} (using default)", unknown);
					opentelemetry_sdk::trace::Sampler::ParentBased(Box::new(
						opentelemetry_sdk::trace::Sampler::AlwaysOn,
					))
				}
			}
		};

		let trace_provider = builder
			.with_sampler(trace_sampler)
			.with_resource(resource.clone())
			.build();

		Some(trace_provider)
	};

	// Fallback to empty provider
	let trace_provider = trace_provider.unwrap_or_else(|| SdkTracerProvider::builder().build());

	let meter_provider = 'provider: {
		if is_disabled {
			break 'provider None;
		}

		let exporter = determine_otel_exporter("OTEL_METRICS_EXPORTER", "metrics");
		let Some(exporter) = exporter else {
			break 'provider None;
		};

		let builder = SdkMeterProvider::builder();

		let builder = match exporter {
			Exporter::Otlp => {
				let protocol = determine_otel_protocol(
					"OTEL_EXPORTER_OTLP_PROTOCOL",
					"OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
					"metrics",
				);

				let Some(protocol) = protocol else {
					break 'provider None;
				};

				let exporter = match protocol {
					Protocol::HttpBinary => opentelemetry_otlp::MetricExporter::builder()
						.with_temporality(temporality)
						.with_http()
						.with_protocol(opentelemetry_otlp::Protocol::HttpBinary)
						.build()?,
					Protocol::HttpJson => opentelemetry_otlp::MetricExporter::builder()
						.with_temporality(temporality)
						.with_http()
						.with_protocol(opentelemetry_otlp::Protocol::HttpJson)
						.build()?,
					Protocol::Grpc => opentelemetry_otlp::MetricExporter::builder()
						.with_temporality(temporality)
						.with_tonic()
						.with_protocol(opentelemetry_otlp::Protocol::Grpc)
						.build()?,
					_ => break 'provider None,
				};

				builder.with_periodic_exporter(exporter)
			}
			Exporter::Console => {
				let exporter = opentelemetry_stdout::MetricExporter::builder()
					.with_temporality(temporality)
					.build();

				builder.with_periodic_exporter(exporter)
			}
		};

		let meter_provider = builder.with_resource(resource.clone()).build();

		Some(meter_provider)
	};

	// Fallback to empty provider
	let meter_provider = meter_provider.unwrap_or_else(|| SdkMeterProvider::builder().build());

	let logs_provider = 'provider: {
		if is_disabled {
			break 'provider None;
		}

		let exporter = determine_otel_exporter("OTEL_LOGS_EXPORTER", "logs");
		let Some(exporter) = exporter else {
			break 'provider None;
		};

		let builder = SdkLoggerProvider::builder();

		let builder = match exporter {
			Exporter::Otlp => {
				let protocol = determine_otel_protocol(
					"OTEL_EXPORTER_OTLP_PROTOCOL",
					"OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
					"logs",
				);

				let Some(protocol) = protocol else {
					break 'provider None;
				};

				let exporter = match protocol {
					Protocol::HttpBinary => opentelemetry_otlp::LogExporter::builder()
						.with_http()
						.with_protocol(opentelemetry_otlp::Protocol::HttpBinary)
						.build()?,
					Protocol::HttpJson => opentelemetry_otlp::LogExporter::builder()
						.with_http()
						.with_protocol(opentelemetry_otlp::Protocol::HttpJson)
						.build()?,
					Protocol::Grpc => opentelemetry_otlp::LogExporter::builder()
						.with_tonic()
						.with_protocol(opentelemetry_otlp::Protocol::Grpc)
						.build()?,
					_ => break 'provider None,
				};

				builder.with_log_processor({
					let processor = BatchLogProcessor::builder(exporter).build();
					FilterEmptyMessages(processor)
				})
			}
			Exporter::Console => {
				let exporter = opentelemetry_stdout::LogExporter::default();

				builder.with_log_processor({
					let processor = SimpleLogProcessor::new(exporter);
					FilterEmptyMessages(processor)
				})
			}
		};

		let logs_provider = builder.with_resource(resource.clone()).build();

		Some(logs_provider)
	};

	let filter = builder.env_filter.unwrap_or_else(|| {
		EnvFilter::new("info")
			.add_directive("hyper=off".parse().unwrap())
			.add_directive("tonic=off".parse().unwrap())
			.add_directive("h2=off".parse().unwrap())
			.add_directive("reqwest=off".parse().unwrap())
	});

	let trace_layer = tracing_opentelemetry::layer()
		.with_tracer(trace_provider.tracer(""))
		.with_tracked_inactivity(true)
		.with_context_activation(true);

	let meter_layer = tracing_opentelemetry::MetricsLayer::new(meter_provider.clone());

	let log_layer: Box<dyn Layer<_> + Send + Sync + 'static> = logs_provider
		.as_ref()
		.map(|logs_provider| {
			opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(logs_provider)
				.boxed()
		})
		.unwrap_or_else(|| tracing_logfmt::layer().boxed());

	let subscriber = Registry::default()
		.with(log_layer)
		.with(trace_layer)
		.with(meter_layer)
		.with(filter);

	// Fallback to empty provider
	let logs_provider = logs_provider.unwrap_or_else(|| SdkLoggerProvider::builder().build());

	// Install as globals
	opentelemetry::global::set_tracer_provider(trace_provider.clone());
	opentelemetry::global::set_meter_provider(meter_provider.clone());
	tracing::subscriber::set_global_default(subscriber)?;

	Ok(Engine {
		trace_provider,
		meter_provider,
		logs_provider,
	})
}

#[derive(Default)]
#[non_exhaustive]
pub struct EngineBuilder {
	env_filter: Option<EnvFilter>,
	temporality: Option<Temporality>,
}

impl EngineBuilder {
	pub fn with_env_filter(self, env_filer: EnvFilter) -> Self {
		EngineBuilder {
			env_filter: Some(env_filer),
			..self
		}
	}

	pub fn with_metric_temporality(self, temporality: Temporality) -> Self {
		EngineBuilder {
			temporality: Some(temporality),
			..self
		}
	}

	pub fn install(self) -> color_eyre::Result<Engine> {
		tracing::subscriber::with_default(self_logger(), || {
			// With the self logger
			install(self)
		})
	}
}

#[must_use]
pub struct Engine {
	trace_provider: SdkTracerProvider,
	meter_provider: SdkMeterProvider,
	logs_provider: SdkLoggerProvider,
}

impl Engine {
	pub fn builder() -> EngineBuilder {
		EngineBuilder::default()
	}

	pub fn trace_provider(&self) -> &SdkTracerProvider {
		&self.trace_provider
	}

	pub fn meter_provider(&self) -> &SdkMeterProvider {
		&self.meter_provider
	}

	pub fn logs_provider(&self) -> &SdkLoggerProvider {
		&self.logs_provider
	}

	pub fn shutdown_with_timeout(mut self, timeout: Duration) {
		shutdown_with_timeout(&mut self, timeout);
	}

	pub fn shutdown(self) {
		self.shutdown_with_timeout(Duration::from_secs(5));
	}
}

impl Drop for Engine {
	fn drop(&mut self) {
		if shutdown_with_timeout(self, Duration::from_secs(5)) {
			warn!("otel: applications must call `rust_otel::Engine::shutdown`");
		}
	}
}

fn shutdown_with_timeout(engine: &mut Engine, timeout: Duration) -> bool {
	std::thread::scope(|scope| {
		let h1 = scope.spawn(|| {
			tracing::subscriber::with_default(self_logger(), || {
				match engine.trace_provider.shutdown_with_timeout(timeout) {
					Err(OTelSdkError::AlreadyShutdown) => false,
					Ok(()) => {
						info!("otel: stopped the trace provider");
						true
					}
					Err(err) => {
						error!("failed to shutdown otel trace provider: {}", err);
						false
					}
				}
			})
		});

		let h2 = scope.spawn(|| {
			tracing::subscriber::with_default(self_logger(), || {
				match engine.meter_provider.shutdown_with_timeout(timeout) {
					Err(OTelSdkError::AlreadyShutdown) => false,
					Ok(()) => {
						info!("otel: stopped the meter provider");
						true
					}
					Err(err) => {
						error!("failed to shutdown otel meter provider: {}", err);
						false
					}
				}
			})
		});

		let h3 = scope.spawn(|| {
			tracing::subscriber::with_default(self_logger(), || {
				match engine.logs_provider.shutdown_with_timeout(timeout) {
					Err(OTelSdkError::AlreadyShutdown) => false,
					Ok(()) => {
						info!("otel: stopped the logs provider");
						true
					}
					Err(err) => {
						error!("failed to shutdown otel logs provider: {}", err);
						false
					}
				}
			})
		});

		h1.join().unwrap() || h2.join().unwrap() || h3.join().unwrap()
	})
}

#[derive(Debug)]
struct FilterEmptyMessages<P>(P);

impl<P> opentelemetry_sdk::logs::LogProcessor for FilterEmptyMessages<P>
where
	P: LogProcessor,
{
	fn emit(
		&self,
		data: &mut opentelemetry_sdk::logs::SdkLogRecord,
		instrumentation: &opentelemetry::InstrumentationScope,
	) {
		// Skip records with an empty body
		// records with don't belong to a trace should be logged anyways
		if data.trace_context().is_some() && data.body().is_none() {
			return;
		}

		self.0.emit(data, instrumentation)
	}

	// Simply forward to the inner processor
	fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
		self.0.force_flush()
	}

	// Simply forward to the inner processor
	fn shutdown_with_timeout(&self, timeout: Duration) -> opentelemetry_sdk::error::OTelSdkResult {
		self.0.shutdown_with_timeout(timeout)
	}

	// Simply forward to the inner processor
	fn shutdown(&self) -> opentelemetry_sdk::error::OTelSdkResult {
		self.0.shutdown()
	}

	// Simply forward to the inner processor
	fn set_resource(&mut self, resource: &opentelemetry_sdk::Resource) {
		self.0.set_resource(resource);
	}
}
