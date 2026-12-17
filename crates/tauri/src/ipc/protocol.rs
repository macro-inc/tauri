// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

use std::{borrow::Cow, sync::Arc};

use crate::{
  Runtime,
  ipc::InvokeResponseBody,
  manager::AppManager,
  webview::{InvokeRequest, UriSchemeProtocolHandler},
};
use http::{
  HeaderValue, Method, Request, StatusCode,
  header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS,
    CONTENT_TYPE,
  },
};
use url::Url;

use super::{CallbackFn, InvokeResponse};

const TAURI_CALLBACK_HEADER_NAME: &str = "Tauri-Callback";
const TAURI_ERROR_HEADER_NAME: &str = "Tauri-Error";
const TAURI_INVOKE_KEY_HEADER_NAME: &str = "Tauri-Invoke-Key";

const TAURI_RESPONSE_HEADER_NAME: &str = "Tauri-Response";
const TAURI_RESPONSE_HEADER_ERROR: &str = "error";
const TAURI_RESPONSE_HEADER_OK: &str = "ok";

pub fn message_handler<R: Runtime>(
  manager: Arc<AppManager<R>>,
) -> crate::runtime::webview::WebviewIpcHandler<crate::EventLoopMessage, R> {
  Box::new(move |webview, request| handle_ipc_message(request, &manager, &webview.label))
}

pub fn get<R: Runtime>(manager: Arc<AppManager<R>>) -> UriSchemeProtocolHandler {
  // WKWebView starts every custom-scheme task on the main thread, so parsing a
  // large JSON body there blocks touch handling and rendering.
  #[cfg(target_os = "ios")]
  return handler(manager, Some(MainThread::Gcd));
  #[cfg(not(target_os = "ios"))]
  handler(manager, None)
}

/// The IPC protocol handler. With a [`MainThread`], each POST request is parsed
/// on one serial worker thread per webview, in the order the requests arrived,
/// and its command is then dispatched on the main thread, where it would have
/// run without the worker. Without one, requests are parsed and dispatched
/// where they arrive.
fn handler<R: Runtime>(
  manager: Arc<AppManager<R>>,
  main_thread: Option<MainThread>,
) -> UriSchemeProtocolHandler {
  let worker = main_thread.and_then(|main_thread| Some((SerialQueue::spawn()?, main_thread)));

  Box::new(move |label, request, responder| {
    let Some((queue, main_thread)) = worker.as_ref().filter(|_| request.method() == Method::POST)
    else {
      return handle_request(&manager, label, request, responder, None);
    };

    let manager = manager.clone();
    let label = label.to_owned();
    let main_thread = *main_thread;
    let responder = answer_on_drop(responder);
    let job: Job =
      Box::new(move || handle_request(&manager, &label, request, responder, Some(main_thread)));
    // The worker outlives the handler, but never drop a request if it is gone.
    if let Err(job) = queue.run(job) {
      job();
    }
  })
}

/// How the IPC worker hands a parsed request to the main thread.
#[derive(Clone, Copy)]
enum MainThread {
  /// The GCD main queue. It is serial, and the main run loop drains it in every
  /// mode. Tasks posted to the event loop instead (`run_on_main_thread`) run
  /// only in the default mode on iOS, so they wait while a scroll view tracks
  /// a touch or decelerates.
  #[cfg(target_os = "ios")]
  Gcd,
  /// The runtime's event loop, so tests can use the mock runtime.
  #[cfg(test)]
  EventLoop,
}

impl MainThread {
  /// Queues `task` to run on the main thread after the tasks queued before it.
  #[cfg_attr(not(any(target_os = "ios", test)), allow(unused_variables))]
  fn run<R: Runtime>(self, webview: &crate::Webview<R>, task: Job) -> crate::Result<()> {
    match self {
      #[cfg(target_os = "ios")]
      Self::Gcd => {
        let _ = webview;
        dispatch2::DispatchQueue::main().exec_async(task);
        Ok(())
      }
      #[cfg(test)]
      Self::EventLoop => webview.run_on_main_thread(task),
    }
  }
}

type Job = Box<dyn FnOnce() + Send>;

/// Wraps `responder` so that a request dropped without an answer (its handling
/// panicked, or its command never reached the main thread) gets a 500, and the
/// page's fetch fails instead of waiting forever.
fn answer_on_drop(responder: crate::UriSchemeResponder) -> crate::UriSchemeResponder {
  struct Unanswered(Option<crate::UriSchemeResponder>);

  impl Drop for Unanswered {
    fn drop(&mut self) {
      if let Some(responder) = self.0.take() {
        log::error!("an IPC request was dropped without an answer");
        responder.respond(cors(
          http::Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .header(CONTENT_TYPE, mime::TEXT_PLAIN.essence_str())
            .body(
              "the IPC request was dropped without an answer"
                .as_bytes()
                .into(),
            )
            .unwrap(),
        ));
      }
    }
  }

  let mut unanswered = Unanswered(Some(responder));
  crate::UriSchemeResponder(Box::new(move |response| {
    if let Some(responder) = unanswered.0.take() {
      responder.respond(response);
    }
  }))
}

/// Lets the page read the response of a request it made from another origin.
fn cors(mut response: http::Response<Cow<'static, [u8]>>) -> http::Response<Cow<'static, [u8]>> {
  response
    .headers_mut()
    .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
  response.headers_mut().insert(
    ACCESS_CONTROL_EXPOSE_HEADERS,
    HeaderValue::from_static(TAURI_RESPONSE_HEADER_NAME),
  );
  response
}

/// One worker thread that runs jobs one at a time, in the order they were sent.
/// IPC requests must reach their handlers in the order the page sent them, so
/// this is a single thread, not a pool: the worker queues each command for the
/// main thread before it parses the next request.
struct SerialQueue(std::sync::mpsc::Sender<Job>);

impl SerialQueue {
  /// Starts the worker; `None` if the thread could not be spawned. The thread
  /// exits when the queue is dropped.
  fn spawn() -> Option<Self> {
    let (sender, receiver) = std::sync::mpsc::channel::<Job>();
    let spawned = std::thread::Builder::new()
      .name("tauri-ipc".into())
      .spawn(move || {
        // The page waits on this thread, as it did on the main thread.
        #[cfg(all(target_vendor = "apple", not(target_os = "macos")))]
        unsafe {
          libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0);
        }
        for job in receiver {
          let run = || std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
          // Release the Objective-C objects each request creates as it goes.
          #[cfg(target_vendor = "apple")]
          let ran = objc2::rc::autoreleasepool(|_| run());
          #[cfg(not(target_vendor = "apple"))]
          let ran = run();
          // The panic dropped the request's responder, which answered it.
          if ran.is_err() {
            log::error!("an IPC request panicked on the IPC worker thread");
          }
        }
      });
    match spawned {
      Ok(_) => Some(Self(sender)),
      Err(_e) => {
        log::error!("failed to spawn the IPC worker thread: {_e}");
        None
      }
    }
  }

  /// Queues `job`, or hands it back if the worker has stopped.
  fn run(&self, job: Job) -> Result<(), Job> {
    self.0.send(job).map_err(|e| e.0)
  }
}

fn handle_request<R: Runtime>(
  manager: &AppManager<R>,
  label: &str,
  request: http::Request<Vec<u8>>,
  responder: crate::UriSchemeResponder,
  main_thread: Option<MainThread>,
) {
  #[cfg(feature = "tracing")]
  let span = tracing::trace_span!(
    "ipc::request",
    kind = "custom-protocol",
    request = tracing::field::Empty
  )
  .entered();

  let respond = move |response: http::Response<Cow<'static, [u8]>>| {
    responder.respond(cors(response));
  };

  match *request.method() {
    Method::POST => {
      if let Some(webview) = manager.get_webview(label) {
        match parse_invoke_request(manager, request) {
          Ok(request) => {
            #[cfg(feature = "tracing")]
            span.record(
              "request",
              match &request.body {
                super::InvokeBody::Json(j) => serde_json::to_string(j).unwrap(),
                super::InvokeBody::Raw(b) => serde_json::to_string(b).unwrap(),
              },
            );
            #[cfg(feature = "tracing")]
            let request_span = tracing::trace_span!("ipc::request::handle", cmd = request.cmd);

            // Dispatch where the request would have been handled without the
            // worker: the main thread holds the plugin store lock while it handles
            // events, so a synchronous plugin command that waits for the main
            // thread must not run on another thread.
            let main_thread_webview = webview.clone();
            let dispatch = move || {
              #[cfg(feature = "tracing")]
              let _handle_span = request_span.clone().entered();
              // The webview may have closed while the request waited; dropping
              // the request answers it (see `answer_on_drop`).
              if main_thread.is_some()
                && crate::sealed::ManagerBase::manager(&webview)
                  .get_webview(webview.label())
                  .is_none()
              {
                log::warn!("dropped an IPC request for a webview that has closed");
                return;
              }
              webview.on_message(
                request,
                Box::new(move |_webview, _cmd, response, _callback, _error| {
                  #[cfg(feature = "tracing")]
                  let _respond_span = tracing::trace_span!(
                    parent: &request_span,
                    "ipc::request::respond"
                  )
                  .entered();

                  #[cfg(feature = "tracing")]
                  let response_span = match &response {
                    InvokeResponse::Ok(InvokeResponseBody::Json(v)) => tracing::trace_span!(
                      "ipc::request::response",
                      response = v,
                      mime_type = tracing::field::Empty
                    )
                    .entered(),
                    InvokeResponse::Ok(InvokeResponseBody::Raw(v)) => tracing::trace_span!(
                      "ipc::request::response",
                      response = format!("{v:?}"),
                      mime_type = tracing::field::Empty
                    )
                    .entered(),
                    InvokeResponse::Err(e) => tracing::trace_span!(
                      "ipc::request::response",
                      error = format!("{e:?}"),
                      mime_type = tracing::field::Empty
                    )
                    .entered(),
                  };

                  let response_header = match &response {
                    InvokeResponse::Ok(_) => TAURI_RESPONSE_HEADER_OK,
                    InvokeResponse::Err(_) => TAURI_RESPONSE_HEADER_ERROR,
                  };

                  let (mut response, mime_type) = match response {
                    InvokeResponse::Ok(InvokeResponseBody::Json(v)) => (
                      http::Response::new(v.into_bytes().into()),
                      mime::APPLICATION_JSON,
                    ),
                    InvokeResponse::Ok(InvokeResponseBody::Raw(v)) => (
                      http::Response::new(v.into()),
                      mime::APPLICATION_OCTET_STREAM,
                    ),
                    InvokeResponse::Err(e) => (
                      http::Response::new(serde_json::to_vec(&e.0).unwrap().into()),
                      mime::APPLICATION_JSON,
                    ),
                  };

                  response
                    .headers_mut()
                    .insert(TAURI_RESPONSE_HEADER_NAME, response_header.parse().unwrap());

                  #[cfg(feature = "tracing")]
                  response_span.record("mime_type", mime_type.essence_str());

                  response.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_str(mime_type.essence_str()).unwrap(),
                  );

                  respond(response);
                }),
              );
            };

            match main_thread {
              None => dispatch(),
              Some(main_thread) => {
                // On failure the request is dropped, which answers it.
                if let Err(_e) = main_thread.run(&main_thread_webview, Box::new(dispatch)) {
                  log::error!("failed to dispatch an IPC request to the main thread: {_e}");
                }
              }
            }
          }
          Err(e) => {
            respond(
              http::Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .header(CONTENT_TYPE, mime::TEXT_PLAIN.essence_str())
                .body(e.into_bytes().into())
                .unwrap(),
            );
          }
        }
      } else {
        respond(
          http::Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .header(CONTENT_TYPE, mime::TEXT_PLAIN.essence_str())
            .body("failed to acquire webview reference".as_bytes().into())
            .unwrap(),
        );
      }
    }

    Method::OPTIONS => {
      let mut r = http::Response::new(Vec::new().into());
      r.headers_mut()
        .insert(ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("*"));

      respond(r);
    }

    _ => {
      let mut r = http::Response::new("only POST and OPTIONS are allowed".as_bytes().into());
      *r.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
      r.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_str(mime::TEXT_PLAIN.essence_str()).unwrap(),
      );
      respond(r);
    }
  }
}

fn handle_ipc_message<R: Runtime>(request: Request<String>, manager: &AppManager<R>, label: &str) {
  let Some(webview) = manager.get_webview(label) else {
    return;
  };

  #[cfg(feature = "tracing")]
  let _span = tracing::trace_span!(
    "ipc::request",
    kind = "post-message",
    uri = request.uri().to_string(),
    request = request.body()
  )
  .entered();

  use serde::{Deserialize, Deserializer};

  #[derive(Default)]
  pub(crate) struct HeaderMap(http::HeaderMap);

  impl<'de> Deserialize<'de> for HeaderMap {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
      D: Deserializer<'de>,
    {
      let map = std::collections::HashMap::<String, String>::deserialize(deserializer)?;
      let mut headers = http::HeaderMap::default();
      for (key, value) in map {
        if let (Ok(key), Ok(value)) = (
          http::header::HeaderName::from_bytes(key.as_bytes()),
          http::HeaderValue::from_str(&value),
        ) {
          headers.insert(key, value);
        } else {
          return Err(serde::de::Error::custom(format!(
            "invalid header `{key}` `{value}`"
          )));
        }
      }
      Ok(Self(headers))
    }
  }

  #[derive(Deserialize, Default)]
  #[serde(rename_all = "camelCase")]
  struct RequestOptions {
    #[serde(default)]
    headers: HeaderMap,
    #[serde(default)]
    custom_protocol_ipc_blocked: bool,
  }

  #[derive(Deserialize)]
  struct Message {
    cmd: String,
    callback: CallbackFn,
    error: CallbackFn,
    payload: serde_json::Value,
    options: Option<RequestOptions>,
    #[serde(rename = "__TAURI_INVOKE_KEY__")]
    invoke_key: String,
  }

  #[allow(unused_mut)]
  let mut invoke_message: Option<crate::Result<Message>> = None;

  #[cfg(feature = "isolation")]
  {
    #[derive(Deserialize)]
    struct IsolationMessage<'a> {
      cmd: String,
      callback: CallbackFn,
      error: CallbackFn,
      payload: crate::utils::pattern::isolation::RawIsolationPayload<'a>,
      options: Option<RequestOptions>,
      #[serde(rename = "__TAURI_INVOKE_KEY__")]
      invoke_key: String,
    }

    if let crate::Pattern::Isolation { crypto_keys, .. } = &*manager.pattern {
      #[cfg(feature = "tracing")]
      let _span = tracing::trace_span!("ipc::request::decrypt_isolation_payload").entered();

      invoke_message.replace(
        serde_json::from_str::<IsolationMessage<'_>>(request.body())
          .map_err(Into::into)
          .and_then(|message| {
            let is_raw =
              message.payload.content_type() == &mime::APPLICATION_OCTET_STREAM.to_string();
            let payload = crypto_keys.decrypt(message.payload)?;
            Ok(Message {
              cmd: message.cmd,
              callback: message.callback,
              error: message.error,
              payload: if is_raw {
                payload.into()
              } else {
                serde_json::from_slice(&payload)?
              },
              options: message.options,
              invoke_key: message.invoke_key,
            })
          }),
      );
    }
  }

  let message = invoke_message.unwrap_or_else(|| {
    #[cfg(feature = "tracing")]
    let _span = tracing::trace_span!("ipc::request::deserialize").entered();
    serde_json::from_str::<Message>(request.body()).map_err(Into::into)
  });

  match message {
    Ok(message) => {
      let options = message.options.unwrap_or_default();

      let request = InvokeRequest {
        cmd: message.cmd,
        callback: message.callback,
        error: message.error,
        url: Url::parse(&request.uri().to_string()).expect("invalid IPC request URL"),
        body: message.payload.into(),
        headers: options.headers.0,
        invoke_key: message.invoke_key,
      };

      #[cfg(feature = "tracing")]
      let request_span = tracing::trace_span!("ipc::request::handle", cmd = request.cmd);

      webview.on_message(
        request,
        Box::new(move |webview, cmd, response, callback, error| {
          use crate::ipc::Channel;

          #[cfg(feature = "tracing")]
          let _respond_span = tracing::trace_span!(
            parent: &request_span,
            "ipc::request::respond"
          )
          .entered();

          fn responder_eval<R: Runtime>(
            webview: &crate::Webview<R>,
            js: crate::Result<String>,
            error: CallbackFn,
          ) {
            let eval_js = js.unwrap_or_else(|e| {
              crate::ipc::format_callback::format(error, &e.to_string())
                .expect("unable to serialize response error string to json")
            });
            let _ = webview.eval(eval_js);
          }

          let can_use_channel_for_response = cmd != crate::ipc::channel::FETCH_CHANNEL_DATA_COMMAND
            && !options.custom_protocol_ipc_blocked;

          #[cfg(feature = "tracing")]
          let mime_type = match &response {
            InvokeResponse::Ok(InvokeResponseBody::Json(_)) => mime::APPLICATION_JSON,
            InvokeResponse::Ok(InvokeResponseBody::Raw(_)) => mime::APPLICATION_OCTET_STREAM,
            InvokeResponse::Err(_) => mime::APPLICATION_JSON,
          };

          #[cfg(feature = "tracing")]
          let _response_span = match &response {
            InvokeResponse::Ok(InvokeResponseBody::Json(v)) => tracing::trace_span!(
              "ipc::request::response",
              response = v,
              mime_type = mime_type.essence_str()
            )
            .entered(),
            InvokeResponse::Ok(InvokeResponseBody::Raw(v)) => tracing::trace_span!(
              "ipc::request::response",
              response = format!("{v:?}"),
              mime_type = mime_type.essence_str()
            )
            .entered(),
            InvokeResponse::Err(e) => tracing::trace_span!(
              "ipc::request::response",
              response = format!("{e:?}"),
              mime_type = mime_type.essence_str()
            )
            .entered(),
          };

          match response {
            InvokeResponse::Ok(InvokeResponseBody::Json(v)) => {
              if !(cfg!(target_os = "macos") || cfg!(target_os = "ios"))
                && (v.starts_with('{') || v.starts_with('['))
                && can_use_channel_for_response
              {
                let _ =
                  Channel::from_callback_fn(webview, callback).send(InvokeResponseBody::Json(v));
              } else {
                responder_eval(
                  &webview,
                  crate::ipc::format_callback::format_result_raw(
                    Result::<_, String>::Ok(v),
                    callback,
                    error,
                  ),
                  error,
                )
              }
            }
            InvokeResponse::Ok(InvokeResponseBody::Raw(v)) => {
              if cfg!(target_os = "macos")
                || cfg!(target_os = "ios")
                || !can_use_channel_for_response
              {
                responder_eval(
                  &webview,
                  crate::ipc::format_callback::format_result(
                    Result::<_, ()>::Ok(v),
                    callback,
                    error,
                  ),
                  error,
                );
              } else {
                let _ =
                  Channel::from_callback_fn(webview, callback).send(InvokeResponseBody::Raw(v));
              }
            }
            InvokeResponse::Err(e) => responder_eval(
              &webview,
              crate::ipc::format_callback::format_result(
                Result::<(), _>::Err(&e.0),
                callback,
                error,
              ),
              error,
            ),
          }
        }),
      );
    }
    Err(e) => {
      #[cfg(feature = "tracing")]
      tracing::trace!("ipc.request.error {e}");

      let _ = webview.eval(format!(
        r#"console.error({})"#,
        serde_json::Value::String(e.to_string())
      ));
    }
  }
}

fn parse_invoke_request<R: Runtime>(
  #[allow(unused_variables)] manager: &AppManager<R>,
  request: http::Request<Vec<u8>>,
) -> std::result::Result<InvokeRequest, String> {
  #[allow(unused_mut)]
  let (parts, mut body) = request.into_parts();

  // skip leading `/`
  let cmd = percent_encoding::percent_decode(&parts.uri.path().as_bytes()[1..])
    .decode_utf8_lossy()
    .to_string();

  // on Android we cannot read the request body
  // so we must ignore it because some commands use the IPC for faster response
  let has_payload = !body.is_empty();

  #[allow(unused_mut)]
  let mut content_type = parts
    .headers
    .get(http::header::CONTENT_TYPE)
    .and_then(|h| h.to_str().ok())
    .map(|mime| mime.parse())
    .unwrap_or(Ok(mime::APPLICATION_OCTET_STREAM))
    .map_err(|_| "unknown content type")?;

  #[cfg(feature = "isolation")]
  if let crate::Pattern::Isolation { crypto_keys, .. } = &*manager.pattern {
    // if the platform does not support request body, we ignore it
    if has_payload {
      #[cfg(feature = "tracing")]
      let _span = tracing::trace_span!("ipc::request::decrypt_isolation_payload").entered();

      (body, content_type) = crate::utils::pattern::isolation::RawIsolationPayload::try_from(&body)
        .and_then(|raw| {
          let content_type = raw
            .content_type()
            .parse()
            .unwrap_or(mime::APPLICATION_OCTET_STREAM);
          Ok((crypto_keys.decrypt(raw)?, content_type))
        })
        .map_err(|e| e.to_string())?;
    }
  }

  let invoke_key = parts
    .headers
    .get(TAURI_INVOKE_KEY_HEADER_NAME)
    .ok_or("missing Tauri-Invoke-Key header")?
    .to_str()
    .map_err(|_| "Tauri invoke key header value must be a string")?
    .to_owned();

  let url = Url::parse(
    parts
      .headers
      .get("Origin")
      .ok_or("missing Origin header")?
      .to_str()
      .map_err(|_| "Origin header value must be a string")?,
  )
  .map_err(|_| "Origin header is not a valid URL")?;

  let callback = CallbackFn(
    parts
      .headers
      .get(TAURI_CALLBACK_HEADER_NAME)
      .ok_or("missing Tauri-Callback header")?
      .to_str()
      .map_err(|_| "Tauri callback header value must be a string")?
      .parse()
      .map_err(|_| "Tauri callback header value must be a numeric string")?,
  );
  let error = CallbackFn(
    parts
      .headers
      .get(TAURI_ERROR_HEADER_NAME)
      .ok_or("missing Tauri-Error header")?
      .to_str()
      .map_err(|_| "Tauri error header value must be a string")?
      .parse()
      .map_err(|_| "Tauri error header value must be a numeric string")?,
  );

  #[cfg(feature = "tracing")]
  let span = tracing::trace_span!("ipc::request::deserialize").entered();

  let body = if content_type == mime::APPLICATION_OCTET_STREAM {
    body.into()
  } else if content_type == mime::APPLICATION_JSON {
    // if the platform does not support request body, we ignore it
    if has_payload {
      serde_json::from_slice::<serde_json::Value>(&body)
        .map_err(|e| e.to_string())?
        .into()
    } else {
      serde_json::Value::Object(Default::default()).into()
    }
  } else {
    return Err(format!("content type {content_type} is not implemented"));
  };

  #[cfg(feature = "tracing")]
  drop(span);

  let payload = InvokeRequest {
    cmd,
    callback,
    error,
    url,
    body,
    headers: parts.headers,
    invoke_key,
  };

  Ok(payload)
}

#[cfg(test)]
mod tests {
  use std::str::FromStr;

  use super::*;
  use crate::{StateManager, Wry, ipc::InvokeBody, manager::AppManager, plugin::PluginStore};
  use http::header::*;
  use serde_json::json;
  use tauri_macros::generate_context;

  #[test]
  fn parse_invoke_request() {
    let context = generate_context!("test/fixture/src-tauri/tauri.conf.json", crate, test = true);
    let manager: AppManager<Wry> = AppManager::with_handlers(
      context,
      PluginStore::default(),
      Box::new(|_| false),
      None,
      #[cfg(any(target_os = "macos", target_os = "ios"))]
      None,
      Default::default(),
      Default::default(),
      StateManager::new(),
      Default::default(),
      #[cfg(all(desktop, feature = "tray-icon"))]
      Default::default(),
      Default::default(),
      Default::default(),
      Default::default(),
      "".into(),
      None,
      crate::generate_invoke_key().unwrap(),
    );

    let cmd = "write_something";
    let url = "tauri://localhost";
    let invoke_key = "1234ahdsjkl123";
    let callback = 12378123;
    let error = 6243;
    let mut headers = HeaderMap::from_iter(vec![
      (
        CONTENT_TYPE,
        HeaderValue::from_str(mime::APPLICATION_OCTET_STREAM.as_ref()).unwrap(),
      ),
      (
        HeaderName::from_str(TAURI_INVOKE_KEY_HEADER_NAME).unwrap(),
        HeaderValue::from_str(invoke_key).unwrap(),
      ),
      (
        HeaderName::from_str(TAURI_CALLBACK_HEADER_NAME).unwrap(),
        HeaderValue::from_str(&callback.to_string()).unwrap(),
      ),
      (
        HeaderName::from_str(TAURI_ERROR_HEADER_NAME).unwrap(),
        HeaderValue::from_str(&error.to_string()).unwrap(),
      ),
      (ORIGIN, HeaderValue::from_str("tauri://localhost").unwrap()),
    ]);

    let mut request = Request::builder().uri(format!("ipc://localhost/{cmd}"));
    *request.headers_mut().unwrap() = headers.clone();

    let body = vec![123, 31, 45];
    let request = request.body(body.clone()).unwrap();
    let invoke_request = super::parse_invoke_request(&manager, request).unwrap();

    assert_eq!(invoke_request.cmd, cmd);
    assert_eq!(invoke_request.callback.0, callback);
    assert_eq!(invoke_request.error.0, error);
    assert_eq!(invoke_request.invoke_key, invoke_key);
    assert_eq!(invoke_request.url, url.parse().unwrap());
    assert_eq!(invoke_request.headers, headers);
    assert_eq!(invoke_request.body, InvokeBody::Raw(body));

    let body = json!({
      "key": 1,
      "anotherKey": "asda",
    });

    headers.insert(
      CONTENT_TYPE,
      HeaderValue::from_str(mime::APPLICATION_JSON.as_ref()).unwrap(),
    );

    let mut request = Request::builder().uri(format!("ipc://localhost/{cmd}"));
    *request.headers_mut().unwrap() = headers.clone();

    let request = request.body(serde_json::to_vec(&body).unwrap()).unwrap();
    let invoke_request = super::parse_invoke_request(&manager, request).unwrap();

    assert_eq!(invoke_request.headers, headers);
    assert_eq!(invoke_request.body, InvokeBody::Json(body));
  }

  /// The origin of the app's own pages, which may call app commands.
  const LOCAL_ORIGIN: &str = if cfg!(any(windows, target_os = "android")) {
    "http://tauri.localhost"
  } else {
    "tauri://localhost"
  };

  /// Whether `response` carries a command's result rather than its error.
  fn succeeded(response: &http::Response<Cow<'static, [u8]>>) -> bool {
    response.status() == StatusCode::OK
      && response
        .headers()
        .get(TAURI_RESPONSE_HEADER_NAME)
        .is_some_and(|value| value == TAURI_RESPONSE_HEADER_OK)
  }

  fn ipc_request(body: serde_json::Value) -> http::Request<Vec<u8>> {
    Request::builder()
      .method(Method::POST)
      .uri("ipc://localhost/record")
      .header(CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())
      .header(TAURI_INVOKE_KEY_HEADER_NAME, crate::test::INVOKE_KEY)
      .header(TAURI_CALLBACK_HEADER_NAME, "1")
      .header(TAURI_ERROR_HEADER_NAME, "2")
      .header(ORIGIN, LOCAL_ORIGIN)
      .body(serde_json::to_vec(&body).unwrap())
      .unwrap()
  }

  /// Each handled request's `n` and the thread its command ran on.
  type Ran = Arc<std::sync::Mutex<Vec<(u64, std::thread::ThreadId)>>>;

  /// An app whose one command records each request in [`Ran`] and answers `n`.
  fn recording_app() -> (crate::App<crate::test::MockRuntime>, Ran) {
    let ran = Arc::new(std::sync::Mutex::new(Vec::new()));
    let ran_ = ran.clone();
    let app = crate::test::mock_builder()
      .invoke_handler(move |invoke| {
        let n = match invoke.message.payload() {
          InvokeBody::Json(body) => body["n"].as_u64().unwrap(),
          InvokeBody::Raw(_) => panic!("expected a JSON body"),
        };
        ran_.lock().unwrap().push((n, std::thread::current().id()));
        invoke.resolver.resolve(n);
        true
      })
      .build(crate::test::mock_context(crate::test::noop_assets()))
      .unwrap();
    (app, ran)
  }

  /// Runs `send` on another thread while the mock event loop runs on this one,
  /// and returns its result. The webview closes when `send` returns or panics,
  /// which ends the event loop, so a failure in `send` fails the test instead
  /// of hanging it.
  fn while_running<T: Send + 'static>(
    app: crate::App<crate::test::MockRuntime>,
    send: impl FnOnce() -> T + Send + 'static,
  ) -> T {
    struct CloseOnDrop(crate::WebviewWindow<crate::test::MockRuntime>);
    impl Drop for CloseOnDrop {
      fn drop(&mut self) {
        let _ = self.0.close();
      }
    }

    let webview = crate::WebviewWindowBuilder::new(&app, "main", Default::default())
      .build()
      .unwrap();
    let mut send = Some(move || {
      let _close = CloseOnDrop(webview);
      send()
    });
    let mut sender = None;
    let result = Arc::new(std::sync::Mutex::new(None));
    let result_ = result.clone();
    app.run(move |_, event| {
      if let crate::RunEvent::Ready = event {
        sender = Some(std::thread::spawn(send.take().unwrap()));
      }
      if let crate::RunEvent::ExitRequested { .. } = event {
        if let Some(sender) = sender.take() {
          *result_.lock().unwrap() = Some(sender.join());
        }
      }
    });
    let result = result
      .lock()
      .unwrap()
      .take()
      .expect("the sender thread ran");
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
  }

  /// What a responder saw: the status, the `n` a command answered with (if it
  /// succeeded), and the thread it answered on.
  #[derive(Debug)]
  struct Answer {
    status: StatusCode,
    n: Option<u64>,
    thread: std::thread::ThreadId,
    thread_name: Option<String>,
    cors: bool,
  }

  fn answer_to(tx: std::sync::mpsc::Sender<Answer>) -> crate::UriSchemeResponder {
    crate::UriSchemeResponder(Box::new(move |response| {
      let thread = std::thread::current();
      let _ = tx.send(Answer {
        status: response.status(),
        n: succeeded(&response)
          .then(|| serde_json::from_slice(response.body()).ok())
          .flatten(),
        thread: thread.id(),
        thread_name: thread.name().map(str::to_owned),
        cors: response.headers().contains_key(ACCESS_CONTROL_ALLOW_ORIGIN),
      });
    }))
  }

  fn recv(rx: &std::sync::mpsc::Receiver<Answer>) -> Answer {
    rx.recv_timeout(std::time::Duration::from_secs(30))
      .expect("the request was answered")
  }

  #[test]
  fn off_thread_handler_dispatches_in_order_on_the_main_thread() {
    use std::sync::mpsc;

    let (app, ran) = recording_app();
    let handler = super::handler(
      app.handle().manager.clone(),
      Some(super::MainThread::EventLoop),
    );
    // The mock event loop handles one message a second.
    let count = 5u64;
    let main_thread = std::thread::current().id();

    // Requests arrive on another thread while the event loop runs on this one.
    let (caller, answers, malformed, options, unknown_webview, wrong_key) =
      while_running(app, move || {
        let (tx, rx) = mpsc::channel();
        for n in 0..count {
          // A large body ahead of small ones must not let them overtake it.
          let body = if n == 0 {
            json!({ "n": n, "pad": vec!["x"; 1 << 20] })
          } else {
            json!({ "n": n })
          };
          handler("main", ipc_request(body), answer_to(tx.clone()));
        }
        let answers = (0..count).map(|_| recv(&rx)).collect::<Vec<_>>();

        // A body that does not parse is answered by the thread that parsed it.
        let mut request = ipc_request(json!({}));
        *request.body_mut() = b"{ not json".to_vec();
        handler("main", request, answer_to(tx.clone()));
        let malformed = recv(&rx);

        // A preflight is answered where it arrives.
        let request = Request::builder()
          .method(Method::OPTIONS)
          .uri("ipc://localhost/record")
          .body(Vec::new())
          .unwrap();
        handler("main", request, answer_to(tx.clone()));
        let options = recv(&rx);

        // A request for a webview that does not exist.
        handler(
          "missing",
          ipc_request(json!({ "n": 100 })),
          answer_to(tx.clone()),
        );
        let unknown_webview = recv(&rx);

        // A request the webview refuses without answering (a wrong invoke key)
        // is answered when it is dropped, exactly once.
        let mut request = ipc_request(json!({ "n": 101 }));
        request
          .headers_mut()
          .insert(TAURI_INVOKE_KEY_HEADER_NAME, "wrong".parse().unwrap());
        handler("main", request, answer_to(tx.clone()));
        let wrong_key = recv(&rx);
        assert!(rx.recv_timeout(std::time::Duration::from_secs(2)).is_err());

        (
          std::thread::current().id(),
          answers,
          malformed,
          options,
          unknown_webview,
          wrong_key,
        )
      });

    // Every command succeeded, and the answers came back in order.
    assert_eq!(
      answers.iter().map(|a| a.n).collect::<Vec<_>>(),
      (0..count).map(Some).collect::<Vec<_>>()
    );
    assert!(answers.iter().all(|a| a.cors));
    let ran = ran.lock().unwrap();
    assert_eq!(
      ran.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
      (0..count).collect::<Vec<_>>()
    );
    assert!(ran.iter().all(|(_, thread)| *thread == main_thread));

    assert_eq!(malformed.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_ne!(malformed.thread, caller);
    assert_ne!(malformed.thread, main_thread);
    assert_eq!(malformed.thread_name.as_deref(), Some("tauri-ipc"));
    assert!(malformed.cors);

    assert_eq!(options.status, StatusCode::OK);
    assert_eq!(options.thread, caller);

    assert_eq!(unknown_webview.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(wrong_key.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(wrong_key.cors);
    assert_eq!(ran.len(), count as usize);
  }

  #[test]
  fn on_thread_handler_dispatches_on_the_calling_thread() {
    use std::sync::mpsc;

    let (app, ran) = recording_app();
    let handler = super::handler(app.handle().manager.clone(), None);
    let (caller, answer) = while_running(app, move || {
      let (tx, rx) = mpsc::channel();
      handler("main", ipc_request(json!({ "n": 7 })), answer_to(tx));
      (std::thread::current().id(), recv(&rx))
    });

    assert_eq!(answer.n, Some(7));
    assert_eq!(answer.thread, caller);
    assert_eq!(*ran.lock().unwrap(), vec![(7, caller)]);
  }

  #[test]
  fn answer_on_drop_answers_exactly_once() {
    use std::sync::mpsc;

    // Dropped without an answer: one 500.
    let (tx, rx) = mpsc::channel();
    drop(super::answer_on_drop(answer_to(tx)));
    assert_eq!(recv(&rx).status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(rx.try_recv().is_err());

    // Answered: that answer only.
    let (tx, rx) = mpsc::channel();
    super::answer_on_drop(answer_to(tx)).respond(http::Response::new(b"1".to_vec()));
    assert_eq!(recv(&rx).status, StatusCode::OK);
    assert!(rx.try_recv().is_err());

    // Dropped by a panic: one 500.
    let (tx, rx) = mpsc::channel();
    let responder = super::answer_on_drop(answer_to(tx));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
      let _responder = responder;
      panic!("handling the request failed");
    }));
    assert!(panicked.is_err());
    assert_eq!(recv(&rx).status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(rx.try_recv().is_err());
  }

  #[test]
  fn serial_queue_answers_a_panicking_job_and_keeps_running() {
    use std::sync::mpsc;

    let queue = super::SerialQueue::spawn().unwrap();
    let (tx, rx) = mpsc::channel();
    let responder = super::answer_on_drop(answer_to(tx.clone()));
    assert!(
      queue
        .run(Box::new(move || {
          let _responder = responder;
          panic!("parsing the request failed");
        }))
        .is_ok()
    );
    let responder = super::answer_on_drop(answer_to(tx));
    assert!(
      queue
        .run(Box::new(
          move || responder.respond(http::Response::new(b"2".to_vec()))
        ))
        .is_ok()
    );

    let first = recv(&rx);
    assert_eq!(first.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(first.thread_name.as_deref(), Some("tauri-ipc"));
    let second = recv(&rx);
    assert_eq!(second.status, StatusCode::OK);
    assert_eq!(second.thread, first.thread);
  }

  #[test]
  #[cfg(feature = "isolation")]
  fn parse_invoke_request_isolation() {
    let context = generate_context!(
      "test/fixture/isolation/src-tauri/tauri.conf.json",
      crate,
      test = false
    );

    let crate::pattern::Pattern::Isolation { crypto_keys, .. } = &context.pattern else {
      unreachable!()
    };

    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).unwrap();

    let body_raw = vec![1, 41, 65, 12, 78];
    let body_bytes = crypto_keys.aes_gcm().encrypt(&nonce, &body_raw).unwrap();
    let isolation_payload_raw = json!({
      "nonce": nonce,
      "payload": body_bytes,
      "contentType":  mime::APPLICATION_OCTET_STREAM.to_string(),
    });

    let body_json = json!({
      "key": 1,
      "anotherKey": "string"
    });
    let body_bytes = crypto_keys
      .aes_gcm()
      .encrypt(&nonce, &serde_json::to_vec(&body_json).unwrap())
      .unwrap();
    let isolation_payload_json = json!({
      "nonce": nonce,
      "payload": body_bytes,
      "contentType":  mime::APPLICATION_JSON.to_string(),
    });

    let manager: AppManager<Wry> = AppManager::with_handlers(
      context,
      PluginStore::default(),
      Box::new(|_| false),
      None,
      #[cfg(any(target_os = "macos", target_os = "ios"))]
      None,
      Default::default(),
      Default::default(),
      StateManager::new(),
      Default::default(),
      #[cfg(all(desktop, feature = "tray-icon"))]
      Default::default(),
      Default::default(),
      Default::default(),
      Default::default(),
      "".into(),
      None,
      crate::generate_invoke_key().unwrap(),
    );

    let cmd = "write_something";
    let url = "tauri://localhost";
    let invoke_key = "1234ahdsjkl123";
    let callback = 12378123;
    let error = 6243;

    let headers = HeaderMap::from_iter(vec![
      (
        CONTENT_TYPE,
        HeaderValue::from_str(mime::APPLICATION_JSON.as_ref()).unwrap(),
      ),
      (
        HeaderName::from_str(TAURI_INVOKE_KEY_HEADER_NAME).unwrap(),
        HeaderValue::from_str(invoke_key).unwrap(),
      ),
      (
        HeaderName::from_str(TAURI_CALLBACK_HEADER_NAME).unwrap(),
        HeaderValue::from_str(&callback.to_string()).unwrap(),
      ),
      (
        HeaderName::from_str(TAURI_ERROR_HEADER_NAME).unwrap(),
        HeaderValue::from_str(&error.to_string()).unwrap(),
      ),
      (ORIGIN, HeaderValue::from_str("tauri://localhost").unwrap()),
    ]);

    let mut request = Request::builder().uri(format!("ipc://localhost/{cmd}"));
    *request.headers_mut().unwrap() = headers.clone();
    let body = serde_json::to_vec(&isolation_payload_raw).unwrap();
    let request = request.body(body).unwrap();
    let invoke_request = super::parse_invoke_request(&manager, request).unwrap();

    assert_eq!(invoke_request.cmd, cmd);
    assert_eq!(invoke_request.callback.0, callback);
    assert_eq!(invoke_request.error.0, error);
    assert_eq!(invoke_request.invoke_key, invoke_key);
    assert_eq!(invoke_request.url, url.parse().unwrap());
    assert_eq!(invoke_request.headers, headers);
    assert_eq!(invoke_request.body, InvokeBody::Raw(body_raw));

    let mut request = Request::builder().uri(format!("ipc://localhost/{cmd}"));
    *request.headers_mut().unwrap() = headers.clone();
    let body = serde_json::to_vec(&isolation_payload_json).unwrap();
    let request = request.body(body).unwrap();
    let invoke_request = super::parse_invoke_request(&manager, request).unwrap();

    assert_eq!(invoke_request.headers, headers);
    assert_eq!(invoke_request.body, InvokeBody::Json(body_json));
  }
}
