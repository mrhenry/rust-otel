pub mod trace {
	pub mod http {
		//! Middleware that adds tracing to a [`Service`] that handles HTTP requests.

		use crate::integrations::{
			http::propagation::HeaderInjector, reqwest::util, tower::trace::http::Http,
		};
		use pin_project::pin_project;
		use reqwest::{Request, Response};
		use std::{
			fmt::Display,
			future::Future,
			pin::Pin,
			task::{Context, Poll, ready},
		};
		use tower_service::Service;
		use tracing::{Level, Span};
		use tracing_opentelemetry::OpenTelemetrySpanExt;

		impl<S> Service<Request> for Http<S>
		where
			S: Service<Request, Response = Response>,
			S::Error: Display,
		{
			type Response = S::Response;
			type Error = S::Error;
			type Future = ResponseFuture<S::Future>;

			fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
				self.inner.poll_ready(cx)
			}

			fn call(&mut self, mut req: Request) -> Self::Future {
				let span = make_request_span(self.level, &mut req);
				let inner = {
					let _enter = span.enter();
					self.inner.call(req)
				};

				ResponseFuture { inner, span }
			}
		}

		/// Response future for [`Http`].
		#[pin_project]
		pub struct ResponseFuture<F> {
			#[pin]
			inner: F,
			span: Span,
		}

		impl<F, E> Future for ResponseFuture<F>
		where
			F: Future<Output = Result<Response, E>>,
			E: Display,
		{
			type Output = Result<Response, E>;

			fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
				let this = self.project();
				let _enter = this.span.enter();

				match ready!(this.inner.poll(cx)) {
					Ok(response) => {
						record_response(this.span, &response);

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

		/// Creates a new [`Span`] for the given request.
		fn make_request_span(level: Level, request: &mut Request) -> Span {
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
						"otel.kind" = "client",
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
						{ URL_PATH } = request.url().path(),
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

			if let Some(query) = request.url().query() {
				span.record(URL_QUERY, query);
			}

			{
				span.record(URL_FULL, tracing::field::display(request.url()));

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
					injector.inject_context(&context, &mut HeaderInjector(request.headers_mut()));
				});
			}

			span
		}

		/// Records fields associated to the response.
		fn record_response(span: &Span, response: &Response) {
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

			if response.status().is_client_error() {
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

		use crate::integrations::{
			reqwest::util,
			tower::metric::http::{Http, MetricsRecord},
		};
		use opentelemetry::KeyValue;
		use opentelemetry_semantic_conventions::trace::{
			ERROR_TYPE, HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, NETWORK_PROTOCOL_NAME,
			NETWORK_PROTOCOL_VERSION, SERVER_ADDRESS, SERVER_PORT, URL_SCHEME,
		};
		use pin_project::pin_project;
		use reqwest::{Request, Response};
		use std::{
			fmt::Display,
			future::Future,
			pin::Pin,
			sync::Arc,
			task::{Context, Poll, ready},
			time::Instant,
		};
		use tower_service::Service;

		impl<S> Service<Request> for Http<S>
		where
			S: Service<Request, Response = Response>,
			S::Error: Display,
		{
			type Response = S::Response;
			type Error = S::Error;
			type Future = ResponseFuture<S::Future>;

			fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
				self.inner.poll_ready(cx)
			}

			fn call(&mut self, req: Request) -> Self::Future {
				let state = ResponseMetricState::new(&req);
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

		impl<F, E> Future for ResponseFuture<F>
		where
			F: Future<Output = Result<Response, E>>,
			E: Display,
		{
			type Output = Result<Response, E>;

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
			fn new(req: &Request) -> Self {
				let start = Instant::now();

				let request_body_size = util::http::http_request_size(req);

				let active_requests_attributes;
				let attributes = {
					let mut attributes = vec![];

					let http_method = util::http::http_method(req.method());
					attributes.push(KeyValue::new(HTTP_REQUEST_METHOD, http_method));

					{
						let util::http::HttpRequestAttributes {
							url_scheme,
							server_address,
							server_port,
						} = util::http::HttpRequestAttributes::from_sent_request(req);

						if let Some(server_address) = server_address {
							attributes
								.push(KeyValue::new(SERVER_ADDRESS, server_address.to_string()));
						}
						if let Some(server_port) = server_port {
							attributes.push(KeyValue::new(SERVER_PORT, server_port.to_string()));
						}
						if let Some(url_scheme) = url_scheme {
							attributes.push(KeyValue::new(URL_SCHEME, url_scheme.to_string()));
						}
					}

					active_requests_attributes = attributes.len();

					attributes.push(KeyValue::new(NETWORK_PROTOCOL_NAME, "http"));

					if let Some(http_version) = util::http::http_version(req.version()) {
						attributes.push(KeyValue::new(NETWORK_PROTOCOL_VERSION, http_version));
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

			fn push_response_attributes<E>(&mut self, res: &Result<Response, E>)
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
		use http_body::Body;
		use reqwest::{Method, Request, Response, Version};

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
		pub fn http_request_size(req: &Request) -> Option<u64> {
			req.headers()
				.get("content-length")
				.and_then(|v| v.to_str().ok())
				.and_then(|v| v.parse().ok())
				.or_else(|| req.body().and_then(|b| b.size_hint().exact()))
		}

		/// Get the size of the HTTP response body from the `Content-Length` header.
		pub fn http_response_size(res: &Response) -> Option<u64> {
			res.headers()
				.get("content-length")
				.and_then(|v| v.to_str().ok())
				.and_then(|v| v.parse().ok())
				.or_else(|| res.content_length())
		}

		const HTTP_DEFAULT_PORT: u16 = 80;
		const HTTPS_DEFAULT_PORT: u16 = 443;

		/// Attributes related to HTTP requests.
		#[derive(Debug)]
		pub struct HttpRequestAttributes<'a> {
			pub url_scheme: Option<&'a str>,
			pub server_address: Option<&'a str>,
			pub server_port: Option<u16>,
		}

		impl<'a> HttpRequestAttributes<'a> {
			/// Extract HTTP request attributes from a sent request.
			pub fn from_sent_request(request: &'a Request) -> Self {
				let url_scheme = Some(request.url().scheme());
				let server_address = request.url().host_str();
				let server_port = request.url().port().or(match url_scheme {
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
	}
}

pub mod builder {
	use std::{fmt, time::Duration};

	use http::{HeaderMap, HeaderName, HeaderValue, Method, Version};
	use reqwest::{Body, IntoUrl, Request, Response, Result};
	use serde::Serialize;

	pub trait ServiceExt:
		tower_service::Service<Request, Response = reqwest::Response> + Clone
	{
		/// Convenience method to make a `GET` request to a URL.
		///
		/// # Errors
		///
		/// This method fails whenever the supplied `Url` cannot be parsed.
		fn get<U: IntoUrl>(&self, url: U) -> RequestBuilder<Self> {
			self.request(Method::GET, url)
		}

		/// Convenience method to make a `POST` request to a URL.
		///
		/// # Errors
		///
		/// This method fails whenever the supplied `Url` cannot be parsed.
		fn post<U: IntoUrl>(&self, url: U) -> RequestBuilder<Self> {
			self.request(Method::POST, url)
		}

		/// Convenience method to make a `PUT` request to a URL.
		///
		/// # Errors
		///
		/// This method fails whenever the supplied `Url` cannot be parsed.
		fn put<U: IntoUrl>(&self, url: U) -> RequestBuilder<Self> {
			self.request(Method::PUT, url)
		}

		/// Convenience method to make a `PATCH` request to a URL.
		///
		/// # Errors
		///
		/// This method fails whenever the supplied `Url` cannot be parsed.
		fn patch<U: IntoUrl>(&self, url: U) -> RequestBuilder<Self> {
			self.request(Method::PATCH, url)
		}

		/// Convenience method to make a `DELETE` request to a URL.
		///
		/// # Errors
		///
		/// This method fails whenever the supplied `Url` cannot be parsed.
		fn delete<U: IntoUrl>(&self, url: U) -> RequestBuilder<Self> {
			self.request(Method::DELETE, url)
		}

		/// Convenience method to make a `HEAD` request to a URL.
		///
		/// # Errors
		///
		/// This method fails whenever the supplied `Url` cannot be parsed.
		fn head<U: IntoUrl>(&self, url: U) -> RequestBuilder<Self> {
			self.request(Method::HEAD, url)
		}

		/// Start building a `Request` with the `Method` and `Url`.
		///
		/// Returns a `RequestBuilder`, which will allow setting headers and
		/// the request body before sending.
		///
		/// # Errors
		///
		/// This method fails whenever the supplied `Url` cannot be parsed.
		fn request<U: IntoUrl>(&self, method: Method, url: U) -> RequestBuilder<Self> {
			RequestBuilder {
				service: self.clone(),
				inner: reqwest::Client::default().request(method, url),
			}
		}
	}

	// Blanket impl
	impl<T> ServiceExt for T where
		T: tower_service::Service<Request, Response = reqwest::Response> + Clone
	{
	}

	pub struct RequestBuilder<S> {
		service: S,
		inner: reqwest::RequestBuilder,
	}

	impl<S> RequestBuilder<S>
	where
		S: tower_service::Service<Request, Response = reqwest::Response>,
		S: Clone,
		S::Error: From<reqwest::Error>,
	{
		// pub(super) fn new(client: S, request: Result<Request>) -> RequestBuilder<S> {}

		/// Assemble a builder starting from an existing `Client` and a `Request`.
		pub fn from_parts(client: S, request: Request) -> RequestBuilder<S> {
			RequestBuilder {
				service: client,
				inner: reqwest::RequestBuilder::from_parts(reqwest::Client::default(), request),
			}
		}

		/// Add a `Header` to this Request.
		pub fn header<K, V>(self, key: K, value: V) -> RequestBuilder<S>
		where
			HeaderName: TryFrom<K>,
			<HeaderName as TryFrom<K>>::Error: Into<http::Error>,
			HeaderValue: TryFrom<V>,
			<HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
		{
			Self {
				inner: self.inner.header(key, value),
				..self
			}
		}

		/// Add a set of Headers to the existing ones on this Request.
		///
		/// The headers will be merged in to any already set.
		pub fn headers(self, headers: HeaderMap) -> RequestBuilder<S> {
			Self {
				inner: self.inner.headers(headers),
				..self
			}
		}

		/// Enable HTTP basic authentication.
		///
		/// ```rust
		/// # use reqwest::Error;
		///
		/// # async fn run() -> Result<(), Error> {
		/// let client = reqwest::Client::new();
		/// let resp = client.delete("http://httpbin.org/delete")
		///     .basic_auth("admin", Some("good password"))
		///     .send()
		///     .await?;
		/// # Ok(())
		/// # }
		/// ```
		pub fn basic_auth<U, P>(self, username: U, password: Option<P>) -> RequestBuilder<S>
		where
			U: fmt::Display,
			P: fmt::Display,
		{
			Self {
				inner: self.inner.basic_auth(username, password),
				..self
			}
		}

		/// Enable HTTP bearer authentication.
		pub fn bearer_auth<T>(self, token: T) -> RequestBuilder<S>
		where
			T: fmt::Display,
		{
			Self {
				inner: self.inner.bearer_auth(token),
				..self
			}
		}

		/// Set the request body.
		pub fn body<T: Into<Body>>(self, body: T) -> RequestBuilder<S> {
			Self {
				inner: self.inner.body(body),
				..self
			}
		}

		/// Enables a request timeout.
		///
		/// The timeout is applied from when the request starts connecting until the
		/// response body has finished. It affects only this request and overrides
		/// the timeout configured using `ClientBuilder::timeout()`.
		pub fn timeout(self, timeout: Duration) -> RequestBuilder<S> {
			Self {
				inner: self.inner.timeout(timeout),
				..self
			}
		}

		/// Sends a multipart/form-data body.
		///
		/// ```
		/// # use reqwest::Error;
		///
		/// # async fn run() -> Result<(), Error> {
		/// let client = reqwest::Client::new();
		/// let form = reqwest::multipart::Form::new()
		///     .text("key3", "value3")
		///     .text("key4", "value4");
		///
		///
		/// let response = client.post("your url")
		///     .multipart(form)
		///     .send()
		///     .await?;
		/// # Ok(())
		/// # }
		/// ```
		///
		/// In additional the request's body, the Content-Type and Content-Length fields are
		/// appropriately set.
		#[cfg(feature = "reqwest-multipart")]
		#[cfg_attr(docsrs, doc(cfg(feature = "reqwest-multipart")))]
		pub fn multipart(self, multipart: reqwest::multipart::Form) -> RequestBuilder<S> {
			Self {
				inner: self.inner.multipart(multipart),
				..self
			}
		}

		/// Modify the query string of the URL.
		///
		/// Modifies the URL of this request, adding the parameters provided.
		/// This method appends and does not overwrite. This means that it can
		/// be called multiple times and that existing query parameters are not
		/// overwritten if the same key is used. The key will simply show up
		/// twice in the query string.
		/// Calling `.query(&[("foo", "a"), ("foo", "b")])` gives `"foo=a&foo=b"`.
		///
		/// # Note
		/// This method does not support serializing a single key-value
		/// pair. Instead of using `.query(("key", "val"))`, use a sequence, such
		/// as `.query(&[("key", "val")])`. It's also possible to serialize structs
		/// and maps into a key-value pair.
		///
		/// # Errors
		/// This method will fail if the object you provide cannot be serialized
		/// into a query string.
		pub fn query<T: Serialize + ?Sized>(self, query: &T) -> RequestBuilder<S> {
			Self {
				inner: self.inner.query(query),
				..self
			}
		}

		/// Set HTTP version
		pub fn version(self, version: Version) -> RequestBuilder<S> {
			Self {
				inner: self.inner.version(version),
				..self
			}
		}

		/// Send a form body.
		///
		/// Sets the body to the url encoded serialization of the passed value,
		/// and also sets the `Content-Type: application/x-www-form-urlencoded`
		/// header.
		///
		/// ```rust
		/// # use reqwest::Error;
		/// # use std::collections::HashMap;
		/// #
		/// # async fn run() -> Result<(), Error> {
		/// let mut params = HashMap::new();
		/// params.insert("lang", "rust");
		///
		/// let client = reqwest::Client::new();
		/// let res = client.post("http://httpbin.org")
		///     .form(&params)
		///     .send()
		///     .await?;
		/// # Ok(())
		/// # }
		/// ```
		///
		/// # Errors
		///
		/// This method fails if the passed value cannot be serialized into
		/// url encoded format
		pub fn form<T: Serialize + ?Sized>(self, form: &T) -> RequestBuilder<S> {
			Self {
				inner: self.inner.form(form),
				..self
			}
		}

		/// Send a JSON body.
		///
		/// # Optional
		///
		/// This requires the optional `json` feature enabled.
		///
		/// # Errors
		///
		/// Serialization can fail if `T`'s implementation of `Serialize` decides to
		/// fail, or if `T` contains a map with non-string keys.
		#[cfg(feature = "reqwest-json")]
		#[cfg_attr(docsrs, doc(cfg(feature = "reqwest-json")))]
		pub fn json<T: Serialize + ?Sized>(self, json: &T) -> RequestBuilder<S> {
			Self {
				inner: self.inner.json(json),
				..self
			}
		}

		// This was a shell only meant to help with rendered documentation.
		// However, docs.rs can now show the docs for the wasm platforms, so this
		// is no longer needed.
		//
		// You should not otherwise depend on this function. It's deprecation
		// is just to nudge people to reduce breakage. It may be removed in a
		// future patch version.
		#[doc(hidden)]
		#[cfg_attr(target_arch = "wasm32", deprecated)]
		pub fn fetch_mode_no_cors(self) -> RequestBuilder<S> {
			Self {
				inner: self.inner.fetch_mode_no_cors(),
				..self
			}
		}

		/// Build a `Request`, which can be inspected, modified and executed with
		/// `Client::execute()`.
		pub fn build(self) -> Result<Request> {
			self.inner.build()
		}

		/// Build a `Request`, which can be inspected, modified and executed with
		/// `Client::execute()`.
		///
		/// This is similar to [`RequestBuilder::build()`], but also returns the
		/// embedded `Client`.
		pub fn build_split(self) -> (S, Result<Request>) {
			(self.service, self.inner.build())
		}

		/// Constructs the Request and sends it to the target URL, returning a
		/// future Response.
		///
		/// # Errors
		///
		/// This method fails if there was an error while sending request,
		/// redirect loop was detected or redirect limit was exhausted.
		///
		/// # Example
		///
		/// ```no_run
		/// # use reqwest::Error;
		/// #
		/// # async fn run() -> Result<(), Error> {
		/// let response = reqwest::Client::new()
		///     .get("https://hyper.rs")
		///     .send()
		///     .await?;
		/// # Ok(())
		/// # }
		/// ```
		pub async fn send(mut self) -> std::result::Result<Response, S::Error> {
			let req = self.inner.build()?;

			let res: Response = self.service.call(req).await?;

			Ok::<_, S::Error>(res)
		}

		/// Attempt to clone the RequestBuilder.
		///
		/// `None` is returned if the RequestBuilder can not be cloned,
		/// i.e. if the request body is a stream.
		///
		/// # Examples
		///
		/// ```
		/// # use reqwest::Error;
		/// #
		/// # fn run() -> Result<(), Error> {
		/// let client = reqwest::Client::new();
		/// let builder = client.post("http://httpbin.org/post")
		///     .body("from a &str!");
		/// let clone = builder.try_clone();
		/// assert!(clone.is_some());
		/// # Ok(())
		/// # }
		/// ```
		pub fn try_clone(&self) -> Option<RequestBuilder<S>> {
			Some(Self {
				service: self.service.clone(),
				inner: self.inner.try_clone()?,
			})
		}
	}
}
