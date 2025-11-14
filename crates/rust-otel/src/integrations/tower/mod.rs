pub mod trace {
	pub mod http {
		//! Middleware that adds tracing to a [`Service`] that handles HTTP requests.

		use crate::integrations::{
			http::propagation::{HeaderExtractor, HeaderInjector},
			tower::util,
		};
		use http::{Request, Response};
		use pin_project::pin_project;
		use std::{
			fmt::Display,
			future::Future,
			pin::Pin,
			task::{Context, Poll, ready},
		};
		use tower_layer::Layer;
		use tower_service::Service;
		use tracing::{Level, Span};
		use tracing_opentelemetry::OpenTelemetrySpanExt;

		/// Describes the relationship between the [`Span`] and the service producing the span.
		#[derive(Clone, Copy, Debug)]
		pub(crate) enum SpanKind {
			/// The span describes a request sent to some remote service.
			Client,
			/// The span describes the server-side handling of a request.
			Server,
		}

		/// [`Layer`] that adds tracing to a [`Service`] that handles HTTP requests.
		#[derive(Clone, Debug)]
		pub struct HttpLayer {
			level: Level,
			kind: SpanKind,
		}

		impl HttpLayer {
			/// [`Span`] are constructed at the given level from server side.
			pub fn server(level: Level) -> Self {
				Self {
					level,
					kind: SpanKind::Server,
				}
			}

			/// [`Span`] are constructed at the given level from client side.
			pub fn client(level: Level) -> Self {
				Self {
					level,
					kind: SpanKind::Client,
				}
			}
		}

		impl<S> Layer<S> for HttpLayer {
			type Service = Http<S>;

			fn layer(&self, inner: S) -> Self::Service {
				Http {
					inner,
					level: self.level,
					kind: self.kind,
				}
			}
		}

		/// Middleware that adds tracing to a [`Service`] that handles HTTP requests.
		#[derive(Clone, Debug)]
		pub struct Http<S> {
			pub(crate) inner: S,
			pub(crate) level: Level,
			pub(crate) kind: SpanKind,
		}

		impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for Http<S>
		where
			S: Service<Request<ReqBody>, Response = Response<ResBody>>,
			S::Error: Display,
		{
			type Response = S::Response;
			type Error = S::Error;
			type Future = ResponseFuture<S::Future>;

			fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
				self.inner.poll_ready(cx)
			}

			fn call(&mut self, mut req: Request<ReqBody>) -> Self::Future {
				let span = make_request_span(self.level, self.kind, &mut req);
				let inner = {
					let _enter = span.enter();
					self.inner.call(req)
				};

				ResponseFuture {
					inner,
					span,
					kind: self.kind,
				}
			}
		}

		/// Response future for [`Http`].
		#[pin_project]
		pub struct ResponseFuture<F> {
			#[pin]
			inner: F,
			span: Span,
			kind: SpanKind,
		}

		impl<F, ResBody, E> Future for ResponseFuture<F>
		where
			F: Future<Output = Result<Response<ResBody>, E>>,
			E: Display,
		{
			type Output = Result<Response<ResBody>, E>;

			fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
				let this = self.project();
				let _enter = this.span.enter();

				match ready!(this.inner.poll(cx)) {
					Ok(response) => {
						record_response(this.span, *this.kind, &response);

						drop(_enter);

						// Drop the span to make sure it doesn't linger in the runtime
						let mut span = Span::none();
						std::mem::swap(this.span, &mut span);

						Poll::Ready(Ok(response))
					}
					Err(err) => {
						record_error(this.span, &err);

						drop(_enter);

						// Drop the span to make sure it doesn't linger in the runtime
						let mut span = Span::none();
						std::mem::swap(this.span, &mut span);

						Poll::Ready(Err(err))
					}
				}
			}
		}

		/// String representation of span kind
		fn span_kind(kind: SpanKind) -> &'static str {
			match kind {
				SpanKind::Client => "client",
				SpanKind::Server => "server",
			}
		}

		/// Creates a new [`Span`] for the given request.
		fn make_request_span<B>(level: Level, kind: SpanKind, request: &mut Request<B>) -> Span {
			use opentelemetry_semantic_conventions::attribute::{
				CLIENT_ADDRESS, CLIENT_PORT, ERROR_MESSAGE, HTTP_REQUEST_HEADER,
				HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, HTTP_ROUTE, NETWORK_PROTOCOL_NAME,
				NETWORK_PROTOCOL_VERSION, SERVER_ADDRESS, SERVER_PORT, URL_FULL, URL_PATH,
				URL_QUERY, URL_SCHEME,
			};
			use tracing::field::Empty;

			macro_rules! make_span {
				($level:expr) => {{
					tracing::span!(
						$level,
						"HTTP",
						"otel.kind" = span_kind(kind),
						"otel.name" = Empty,
						"otel.status_code" = Empty,
						{ CLIENT_ADDRESS } = Empty,
						{ CLIENT_PORT } = Empty,
						{ ERROR_MESSAGE } = Empty,
						{ HTTP_REQUEST_METHOD } = Empty,
						{ HTTP_RESPONSE_STATUS_CODE } = Empty,
						{ HTTP_ROUTE } = Empty,
						{ NETWORK_PROTOCOL_NAME } = "http",
						{ NETWORK_PROTOCOL_VERSION } = util::http::http_version(request.version()),
						{ SERVER_ADDRESS } = Empty,
						{ SERVER_PORT } = Empty,
						{ URL_FULL } = Empty,
						{ URL_PATH } = request.uri().path(),
						{ URL_QUERY } = Empty,
						{ URL_SCHEME } = Empty,
					)
				}};
			}

			let span = match level {
				Level::ERROR => make_span!(Level::ERROR),
				Level::WARN => make_span!(Level::WARN),
				Level::INFO => make_span!(Level::INFO),
				Level::DEBUG => make_span!(Level::DEBUG),
				Level::TRACE => make_span!(Level::TRACE),
			};

			let http_method = util::http::http_method(request.method());
			span.record(HTTP_REQUEST_METHOD, http_method);

			for (header_name, header_value) in request.headers().iter() {
				if header_value.is_sensitive() {
					let attribute_name = format!("{}.{}", HTTP_REQUEST_HEADER, header_name);
					span.set_attribute(attribute_name, "[REDACTED:SENSITIVE]");
					continue;
				}
				if let Ok(attribute_value) = header_value.to_str() {
					let attribute_name = format!("{}.{}", HTTP_REQUEST_HEADER, header_name);
					span.set_attribute(attribute_name, attribute_value.to_owned());
				}
			}

			if let Some(query) = request.uri().query() {
				span.record(URL_QUERY, query);
			}

			match kind {
				SpanKind::Client => {
					span.record(URL_FULL, tracing::field::display(request.uri()));

					let util::http::HttpRequestAttributes {
						url_scheme,
						server_address,
						server_port,
					} = util::http::HttpRequestAttributes::from_sent_request(request);

					if let Some(server_address) = server_address {
						span.record(SERVER_ADDRESS, server_address);
					}
					if let Some(server_port) = server_port {
						span.record(SERVER_PORT, server_port);
					}
					if let Some(url_scheme) = url_scheme {
						span.record(URL_SCHEME, url_scheme);
					}

					let context = span.context();
					opentelemetry::global::get_text_map_propagator(|injector| {
						injector
							.inject_context(&context, &mut HeaderInjector(request.headers_mut()));
					});
				}
				SpanKind::Server => {
					if let Some(http_route) = util::http::http_route(request) {
						span.record("otel.name", format!("{} {}", http_method, http_route));
						span.record(HTTP_ROUTE, http_route);
					}
					if let Some(client_address) = util::http::client_address(request) {
						let ip = client_address.ip();
						span.record(CLIENT_ADDRESS, tracing::field::display(ip));
						span.record(CLIENT_PORT, client_address.port());
					}

					let util::http::HttpRequestAttributes {
						url_scheme,
						server_address,
						server_port,
					} = util::http::HttpRequestAttributes::from_recv_request(request);

					if let Some(server_address) = server_address {
						span.record(SERVER_ADDRESS, server_address);
					}
					if let Some(server_port) = server_port {
						span.record(SERVER_PORT, server_port);
					}
					if let Some(url_scheme) = url_scheme {
						span.record(URL_SCHEME, url_scheme);
					}

					let context = opentelemetry::global::get_text_map_propagator(|extractor| {
						extractor.extract(&HeaderExtractor(request.headers_mut()))
					});
					if let Err(err) = span.set_parent(context) {
						tracing::warn!("Failed to set parent span: {err}");
					}
				}
			}

			span
		}

		/// Records fields associated to the response.
		fn record_response<B>(span: &Span, kind: SpanKind, response: &Response<B>) {
			use opentelemetry_semantic_conventions::attribute::{
				HTTP_RESPONSE_HEADER, HTTP_RESPONSE_STATUS_CODE,
			};

			span.record(HTTP_RESPONSE_STATUS_CODE, response.status().as_u16() as i64);

			for (header_name, header_value) in response.headers().iter() {
				if header_value.is_sensitive() {
					let attribute_name = format!("{}.{}", HTTP_RESPONSE_HEADER, header_name);
					span.set_attribute(attribute_name, "[REDACTED:SENSITIVE]");
					continue;
				}
				if let Ok(attribute_value) = header_value.to_str() {
					let attribute_name = format!("{}.{}", HTTP_RESPONSE_HEADER, header_name);
					span.set_attribute(attribute_name, attribute_value.to_owned());
				}
			}

			if let SpanKind::Client = kind
				&& response.status().is_client_error()
			{
				span.record("otel.status_code", "ERROR");
			}
			if response.status().is_server_error() {
				span.record("otel.status_code", "ERROR");
			}
		}

		/// Records the error message.
		fn record_error<E: Display>(span: &Span, err: &E) {
			use opentelemetry_semantic_conventions::attribute::ERROR_MESSAGE;

			span.record("otel.status_code", "ERROR");
			span.record(ERROR_MESSAGE, err.to_string());
		}
	}
}

pub mod metric {
	pub mod http {
		//! Middleware that adds metrics to a [`Service`] that handles HTTP requests.

		use crate::integrations::tower::util;
		use http::{Request, Response};
		use http_body::Body;
		use opentelemetry::{
			KeyValue,
			metrics::{Histogram, Meter, UpDownCounter},
		};
		use opentelemetry_semantic_conventions::{
			metric::{
				HTTP_CLIENT_ACTIVE_REQUESTS, HTTP_CLIENT_REQUEST_BODY_SIZE,
				HTTP_CLIENT_REQUEST_DURATION, HTTP_CLIENT_RESPONSE_BODY_SIZE,
				HTTP_SERVER_ACTIVE_REQUESTS, HTTP_SERVER_REQUEST_BODY_SIZE,
				HTTP_SERVER_REQUEST_DURATION, HTTP_SERVER_RESPONSE_BODY_SIZE,
			},
			trace::{
				ERROR_TYPE, HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, HTTP_ROUTE,
				NETWORK_PROTOCOL_NAME, NETWORK_PROTOCOL_VERSION, SERVER_ADDRESS, SERVER_PORT,
				URL_SCHEME,
			},
		};
		use pin_project::pin_project;
		use std::{
			fmt::Display,
			future::Future,
			pin::Pin,
			sync::Arc,
			task::{Context, Poll, ready},
			time::Instant,
		};
		use tower_layer::Layer;
		use tower_service::Service;

		/// The side from which metrics are recorded.
		#[derive(Clone, Copy, Debug)]
		pub(crate) enum MetricSide {
			/// The span describes a request sent to some remote service.
			Client,
			/// The span describes the server-side handling of a request.
			Server,
		}

		#[derive(Debug)]
		pub(crate) struct MetricsRecord {
			pub(crate) side: MetricSide,
			pub(crate) request_duration: Histogram<f64>,
			pub(crate) active_requests: UpDownCounter<i64>,
			pub(crate) request_body_size: Histogram<u64>,
			pub(crate) response_body_size: Histogram<u64>,
		}

		impl MetricsRecord {
			fn server(meter: &Meter) -> Self {
				Self {
					side: MetricSide::Server,
					request_duration: meter
						.f64_histogram(HTTP_SERVER_REQUEST_DURATION)
						.with_description("Duration of HTTP server requests")
						.with_unit("s")
						.with_boundaries(vec![
							0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0,
							7.5, 10.0,
						])
						.build(),
					active_requests: meter
						.i64_up_down_counter(HTTP_SERVER_ACTIVE_REQUESTS)
						.with_description("Number of active HTTP server requests")
						.with_unit("{request}")
						.build(),
					request_body_size: meter
						.u64_histogram(HTTP_SERVER_REQUEST_BODY_SIZE)
						.with_description("Size of HTTP server request body")
						.with_unit("By")
						.build(),
					response_body_size: meter
						.u64_histogram(HTTP_SERVER_RESPONSE_BODY_SIZE)
						.with_description("Size of HTTP server response body")
						.with_unit("By")
						.build(),
				}
			}

			fn client(meter: &Meter) -> Self {
				Self {
					side: MetricSide::Client,
					request_duration: meter
						.f64_histogram(HTTP_CLIENT_REQUEST_DURATION)
						.with_description("Duration of HTTP client requests")
						.with_unit("s")
						.with_boundaries(vec![
							0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0,
							7.5, 10.0,
						])
						.build(),
					request_body_size: meter
						.u64_histogram(HTTP_CLIENT_REQUEST_BODY_SIZE)
						.with_description("Size of HTTP client request body")
						.with_unit("By")
						.build(),
					response_body_size: meter
						.u64_histogram(HTTP_CLIENT_RESPONSE_BODY_SIZE)
						.with_description("Size of HTTP client response body")
						.with_unit("By")
						.build(),
					active_requests: meter
						.i64_up_down_counter(HTTP_CLIENT_ACTIVE_REQUESTS)
						.with_description("Number of active HTTP client requests")
						.with_unit("{request}")
						.build(),
				}
			}
		}

		/// [`Layer`] that adds tracing to a [`Service`] that handles HTTP requests.
		#[derive(Clone, Debug)]
		pub struct HttpLayer {
			record: Arc<MetricsRecord>,
		}

		impl HttpLayer {
			/// Metrics are recorded from server side.
			pub fn server(meter: &Meter) -> Self {
				let record = MetricsRecord::server(meter);
				Self {
					record: Arc::new(record),
				}
			}

			/// Metrics are recorded from client side.
			pub fn client(meter: &Meter) -> Self {
				let record = MetricsRecord::client(meter);
				Self {
					record: Arc::new(record),
				}
			}
		}

		impl<S> Layer<S> for HttpLayer {
			type Service = Http<S>;

			fn layer(&self, inner: S) -> Self::Service {
				Http {
					inner,
					record: Arc::clone(&self.record),
				}
			}
		}

		/// Middleware that adds tracing to a [`Service`] that handles HTTP requests.
		#[derive(Clone, Debug)]
		pub struct Http<S> {
			pub(crate) inner: S,
			pub(crate) record: Arc<MetricsRecord>,
		}

		impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for Http<S>
		where
			S: Service<Request<ReqBody>, Response = Response<ResBody>>,
			S::Error: Display,
			ReqBody: Body,
			ResBody: Body,
		{
			type Response = S::Response;
			type Error = S::Error;
			type Future = ResponseFuture<S::Future>;

			fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
				self.inner.poll_ready(cx)
			}

			fn call(&mut self, req: Request<ReqBody>) -> Self::Future {
				let side = self.record.side;
				let state = ResponseMetricState::new(side, &req);
				let record = Arc::clone(&self.record);
				let inner = self.inner.call(req);

				record
					.active_requests
					.add(1, state.active_requests_attributes());

				ResponseFuture {
					inner,
					record,
					state,
				}
			}
		}

		/// Response future for [`Http`].
		#[pin_project]
		pub struct ResponseFuture<F> {
			#[pin]
			inner: F,
			record: Arc<MetricsRecord>,
			state: ResponseMetricState,
		}

		impl<F, ResBody, E> Future for ResponseFuture<F>
		where
			F: Future<Output = Result<Response<ResBody>, E>>,
			ResBody: Body,
			E: Display,
		{
			type Output = Result<Response<ResBody>, E>;

			fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
				let this = self.project();

				let inner_response = ready!(this.inner.poll(cx));
				let duration = this.state.elapsed_seconds();

				this.state.push_response_attributes(&inner_response);

				this.record
					.request_duration
					.record(duration, this.state.attributes());

				this.record
					.active_requests
					.add(-1, this.state.active_requests_attributes());

				if let Some(request_body_size) = this.state.request_body_size {
					this.record
						.request_body_size
						.record(request_body_size, this.state.attributes());
				}

				if let Ok(response) = inner_response.as_ref()
					&& let Some(response_size) = util::http::http_response_size(response)
				{
					this.record
						.response_body_size
						.record(response_size, this.state.attributes());
				}

				Poll::Ready(inner_response)
			}
		}

		struct ResponseMetricState {
			start: Instant,
			/// The size of the request body.
			request_body_size: Option<u64>,
			/// Attributes to add to the metrics.
			attributes: Vec<KeyValue>,
			/// The number of attributes that are used for only for active requests counter.
			active_requests_attributes: usize,
		}

		impl ResponseMetricState {
			fn new<B: Body>(side: MetricSide, req: &Request<B>) -> Self {
				let start = Instant::now();

				let request_body_size = util::http::http_request_size(req);

				let active_requests_attributes;
				let attributes = {
					let mut attributes = vec![];

					let http_method = util::http::http_method(req.method());
					attributes.push(KeyValue::new(HTTP_REQUEST_METHOD, http_method));

					match side {
						// For client side the protocol is the URL.
						MetricSide::Client => {
							let util::http::HttpRequestAttributes {
								url_scheme,
								server_address,
								server_port,
							} = util::http::HttpRequestAttributes::from_sent_request(req);

							if let Some(server_address) = server_address {
								attributes.push(KeyValue::new(
									SERVER_ADDRESS,
									server_address.to_string(),
								));
							}
							if let Some(server_port) = server_port {
								attributes
									.push(KeyValue::new(SERVER_PORT, server_port.to_string()));
							}
							if let Some(url_scheme) = url_scheme {
								attributes.push(KeyValue::new(URL_SCHEME, url_scheme.to_string()));
							}
						}
						MetricSide::Server => {
							let util::http::HttpRequestAttributes {
								url_scheme,
								server_address,
								server_port,
							} = util::http::HttpRequestAttributes::from_recv_request(req);

							if let Some(server_address) = server_address {
								attributes.push(KeyValue::new(
									SERVER_ADDRESS,
									server_address.to_string(),
								));
							}
							if let Some(server_port) = server_port {
								attributes
									.push(KeyValue::new(SERVER_PORT, server_port.to_string()));
							}
							if let Some(url_scheme) = url_scheme {
								attributes.push(KeyValue::new(URL_SCHEME, url_scheme.to_string()));
							}
						}
					};

					active_requests_attributes = attributes.len();

					attributes.push(KeyValue::new(NETWORK_PROTOCOL_NAME, "http"));

					if let Some(http_version) = util::http::http_version(req.version()) {
						attributes.push(KeyValue::new(NETWORK_PROTOCOL_VERSION, http_version));
					}

					if let Some(http_route) = util::http::http_route(req) {
						attributes.push(KeyValue::new(HTTP_ROUTE, http_route.to_string()));
					}

					attributes
				};

				Self {
					start,
					request_body_size,
					attributes,
					active_requests_attributes,
				}
			}

			fn push_response_attributes<B, E>(&mut self, res: &Result<Response<B>, E>)
			where
				E: Display,
			{
				match res {
					Ok(response) => {
						self.attributes.push(KeyValue::new(
							HTTP_RESPONSE_STATUS_CODE,
							response.status().as_u16() as i64,
						));
					}
					Err(err) => {
						self.attributes
							.push(KeyValue::new(ERROR_TYPE, err.to_string()));
					}
				}
			}

			/// Returns the elapsed time since the request was created in seconds.
			fn elapsed_seconds(&self) -> f64 {
				self.start.elapsed().as_secs_f64()
			}

			/// Return the attributes for each metric.
			fn attributes(&self) -> &[KeyValue] {
				&self.attributes[..]
			}

			/// Returns the attributes used for active requests counter.
			fn active_requests_attributes(&self) -> &[KeyValue] {
				&self.attributes[..self.active_requests_attributes]
			}
		}
	}
}

mod util {
	pub(super) mod http {
		use http::{Method, Request, Version};
		use http_body::Body;
		use std::str::FromStr;

		/// String representation of HTTP method
		pub fn http_method(method: &Method) -> &'static str {
			match *method {
				Method::GET => "GET",
				Method::POST => "POST",
				Method::PUT => "PUT",
				Method::DELETE => "DELETE",
				Method::HEAD => "HEAD",
				Method::OPTIONS => "OPTIONS",
				Method::CONNECT => "CONNECT",
				Method::PATCH => "PATCH",
				Method::TRACE => "TRACE",
				_ => "_OTHER",
			}
		}

		/// String representation of network protocol version
		pub fn http_version(version: Version) -> Option<&'static str> {
			match version {
				Version::HTTP_09 => Some("0.9"),
				Version::HTTP_10 => Some("1.0"),
				Version::HTTP_11 => Some("1.1"),
				Version::HTTP_2 => Some("2"),
				Version::HTTP_3 => Some("3"),
				_ => None,
			}
		}

		/// Get the size of the HTTP request body from the `Content-Length` header.
		pub fn http_request_size<B: Body>(req: &Request<B>) -> Option<u64> {
			req.headers()
				.get("content-length")
				.and_then(|v| v.to_str().ok())
				.and_then(|v| v.parse().ok())
				.or_else(|| req.body().size_hint().exact())
		}

		/// Get the size of the HTTP response body from the `Content-Length` header.
		pub fn http_response_size<B: Body>(res: &http::Response<B>) -> Option<u64> {
			res.headers()
				.get("content-length")
				.and_then(|v| v.to_str().ok())
				.and_then(|v| v.parse().ok())
				.or_else(|| res.body().size_hint().exact())
		}

		pub fn http_route<B>(req: &http::Request<B>) -> Option<&str> {
			if cfg!(feature = "axum") {
				use axum::extract::MatchedPath;
				return req
					.extensions()
					.get::<MatchedPath>()
					.map(|matched_path| matched_path.as_str());
			}

			None
		}

		pub fn client_address<B>(req: &http::Request<B>) -> Option<&'_ std::net::SocketAddr> {
			if cfg!(feature = "axum") {
				use axum::extract::ConnectInfo;
				return req
					.extensions()
					.get::<ConnectInfo<std::net::SocketAddr>>()
					.map(|ConnectInfo(addr)| addr);
			}

			None
		}

		const HTTP_DEFAULT_PORT: u16 = 80;
		const HTTPS_DEFAULT_PORT: u16 = 443;

		const X_FORWARDED_PROTO: http::HeaderName =
			http::HeaderName::from_static("x-forwarded-proto");
		const X_FORWARDED_HOST: http::HeaderName =
			http::HeaderName::from_static("x-forwarded-host");

		/// Attributes related to HTTP requests.
		#[derive(Debug)]
		pub struct HttpRequestAttributes<'a> {
			pub url_scheme: Option<&'a str>,
			pub server_address: Option<&'a str>,
			pub server_port: Option<u16>,
		}

		impl<'a> HttpRequestAttributes<'a> {
			/// Extract HTTP request attributes from a sent request.
			pub fn from_sent_request<B>(request: &'a Request<B>) -> Self {
				let url_scheme = request.uri().scheme_str();
				let server_address = request.uri().host();
				let server_port = request.uri().port_u16().or(match url_scheme {
					Some("http") => Some(HTTP_DEFAULT_PORT),
					Some("https") => Some(HTTPS_DEFAULT_PORT),
					_ => None,
				});

				Self {
					url_scheme,
					server_address,
					server_port,
				}
			}

			/// Extract HTTP request attributes from a received request.
			pub fn from_recv_request<B>(request: &'a Request<B>) -> Self {
				let (host, url_scheme) = request
					.headers()
					.get(http::header::FORWARDED)
					.map(Forwarded::parse_header_value)
					.map(|Forwarded { host, proto }| (host, proto))
					.unwrap_or_default();

				let host = host
					.or_else(|| {
						request
							.headers()
							.get(X_FORWARDED_HOST)
							.and_then(|v| v.to_str().ok())
					})
					.or_else(|| {
						request
							.headers()
							.get(http::header::HOST)
							.and_then(|v| v.to_str().ok())
					});

				let url_scheme = url_scheme.or_else(|| {
					request
						.headers()
						.get(X_FORWARDED_PROTO)
						.and_then(|v| v.to_str().ok())
				});

				let (server_address, server_port) = host
					.and_then(|host| host.split_once(':'))
					.map_or_else(|| (host, None), |(host, port)| (Some(host), Some(port)));

				let server_port = server_port
					.and_then(|server_port| u16::from_str(server_port).ok())
					.or(match url_scheme {
						Some("http") => Some(HTTP_DEFAULT_PORT),
						Some("https") => Some(HTTPS_DEFAULT_PORT),
						_ => None,
					});

				Self {
					url_scheme,
					server_address,
					server_port,
				}
			}
		}

		/// Parsed `Forwarded` header.
		struct Forwarded<'a> {
			host: Option<&'a str>,
			proto: Option<&'a str>,
		}

		impl<'a> Forwarded<'a> {
			/// Parse the `Forwarded` header value.
			fn parse_header_value(header_value: &'a http::HeaderValue) -> Self {
				let header_value = header_value.as_bytes();
				let mut proxies = header_value.split(|c| *c == b',');
				let Some(proxy) = proxies.next_back() else {
					return Forwarded {
						host: None,
						proto: None,
					};
				};

				let mut host = None;
				let mut proto = None;

				let directives = proxy.split(|c| *c == b';');
				for directive in directives {
					let directive = directive.trim_ascii();
					if let Some(directive_host) = directive.strip_prefix_ignore_ascii_case(b"host=")
					{
						host = std::str::from_utf8(directive_host).ok();
					}
					if let Some(directive_proto) =
						directive.strip_prefix_ignore_ascii_case(b"proto=")
					{
						proto = std::str::from_utf8(directive_proto).ok();
					}
				}

				Self { host, proto }
			}
		}

		trait ByteSliceExt {
			fn strip_prefix_ignore_ascii_case(&self, prefix: &[u8]) -> Option<&[u8]>;
		}

		impl ByteSliceExt for [u8] {
			fn strip_prefix_ignore_ascii_case(&self, prefix: &[u8]) -> Option<&[u8]> {
				if self.len() < prefix.len() {
					return None;
				}

				self.iter()
					.zip(prefix.iter())
					.all(|(a, b)| a.eq_ignore_ascii_case(b))
					.then(|| &self[prefix.len()..])
			}
		}
	}
}
