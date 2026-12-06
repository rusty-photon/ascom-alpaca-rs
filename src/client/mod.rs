#[cfg(feature = "criterion")]
mod benches;
#[cfg(feature = "criterion")]
pub use benches::benches;

mod discovery;
pub use discovery::{BoundClient as BoundDiscoveryClient, Client as DiscoveryClient};

mod transaction;
pub(crate) use transaction::*;

mod response;
pub(crate) use response::Response;

#[cfg(feature = "test")]
pub(crate) mod test;

use crate::api::{ConfiguredDevice, DeviceType, ServerInfo, TypedDevice};
use crate::params::{Action, ActionParams, Method};
use crate::response::ValueResponse;
use crate::{ASCOMError, ASCOMResult};
use eyre::ContextCompat;
use mime::Mime;
use reqwest::header::CONTENT_TYPE;
use reqwest::{IntoUrl, RequestBuilder};
use serde::{Deserialize, Serialize};
use std::fmt::Debug;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::{Arc, LazyLock};
use tracing::Instrument;

#[derive(Deserialize)]
#[serde(untagged)]
enum FallibleDeviceType {
    Known(DeviceType),
    Unknown(String),
}

#[derive(Debug)]
pub(crate) struct RawDeviceClient {
    pub(crate) inner: RawClient,
    pub(crate) name: String,
    pub(crate) unique_id: String,
}

impl RawDeviceClient {
    pub(crate) async fn exec_action<Resp>(&self, action: impl Action) -> ASCOMResult<Resp>
    where
        ASCOMResult<Resp>: Response,
    {
        self.inner
            .request::<ASCOMResult<Resp>>(action.into_parts())
            .await
            .unwrap_or_else(|err| Err(ASCOMError::unspecified(err)))
    }
}

pub(crate) static REQWEST: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("ascom-alpaca-rs")
        .build()
        .expect("failed to create reqwest client")
});

#[derive(Clone, derive_more::Debug)]
pub(crate) struct RawClient {
    #[debug(r#""{base_url}""#)]
    pub(crate) base_url: reqwest::Url,
    pub(crate) client_id: NonZeroU32,
    #[debug(skip)]
    pub(crate) http: reqwest::Client,
}

impl RawClient {
    pub(crate) fn new_with_client(
        base_url: reqwest::Url,
        http: reqwest::Client,
    ) -> eyre::Result<Self> {
        eyre::ensure!(
            !base_url.cannot_be_a_base(),
            "{} is not a valid base URL",
            base_url,
        );
        Ok(Self {
            base_url,
            client_id: rand::random(),
            http,
        })
    }

    pub(crate) async fn request<Resp: Response>(
        &self,
        ActionParams {
            action,
            method,
            params,
        }: ActionParams<impl Serialize + Send>,
    ) -> eyre::Result<Resp> {
        let request_transaction = RequestTransaction::new(self.client_id);

        let span = tracing::error_span!(
            "Alpaca transaction",
            action,
            client_transaction_id = request_transaction.client_transaction_id,
            client_id = request_transaction.client_id,
        );

        async move {
            tracing::debug!(?method, params = ?serdebug::debug(&params), base_url = %self.base_url, "Sending request");

            let mut request = self.http.request(method.into(), self.base_url.join(action)?);

            let add_params = match method {
                Method::Get => RequestBuilder::query,
                Method::Put => RequestBuilder::form,
            };
            request = add_params(
                request,
                &RequestWithTransaction {
                    transaction: request_transaction,
                    params,
                },
            );

            request = Resp::prepare_reqwest(request);

            let response = request.send().await?.error_for_status()?;
            let mime_type = response
                .headers()
                .get(CONTENT_TYPE)
                .context("Missing Content-Type header")?
                .to_str()?
                .parse::<Mime>()?;
            let bytes = response.bytes().await?;
            let ResponseWithTransaction {
                transaction: response_transaction,
                response,
            } = Resp::from_reqwest(mime_type, &bytes)?;

            tracing::debug!(
                server_transaction_id = response_transaction.server_transaction_id,
                "Received response",
            );

            match response_transaction.client_transaction_id {
                Some(received_client_transaction_id)
                    if received_client_transaction_id
                        != request_transaction.client_transaction_id =>
                {
                    tracing::warn!(
                        sent = request_transaction.client_transaction_id,
                        received = received_client_transaction_id,
                        "ClientTransactionID mismatch",
                    );
                }
                _ => {}
            }

            Ok::<_, eyre::Error>(response)
        }
        .instrument(span)
        .await
    }

    pub(crate) fn join_url(&self, path: &str) -> eyre::Result<Self> {
        Ok(Self {
            base_url: self.base_url.join(path)?,
            client_id: self.client_id,
            http: self.http.clone(),
        })
    }
}

/// Alpaca client.
#[derive(Debug)]
pub struct Client {
    inner: RawClient,
}

impl Client {
    /// Create a new client with given server URL.
    pub fn new(base_url: impl IntoUrl) -> eyre::Result<Self> {
        Self::new_with_client(base_url, REQWEST.clone())
    }

    /// Create a new client with a caller-provided [`reqwest::Client`].
    ///
    /// This allows injecting a custom HTTP client configured with TLS CA
    /// trust, HTTP Basic Auth default headers, or other settings that the
    /// default client does not provide.
    pub fn new_with_client(base_url: impl IntoUrl, client: reqwest::Client) -> eyre::Result<Self> {
        RawClient::new_with_client(base_url.into_url()?, client).map(|inner| Self { inner })
    }

    /// Create a new client with given server address.
    pub fn new_from_addr(addr: impl Into<SocketAddr>) -> Self {
        Self::new(format!("http://{}/", addr.into()))
            .expect("creating client from an address should always succeed")
    }

    /// Get a list of all devices registered on the server.
    pub async fn get_devices(&self) -> eyre::Result<impl Iterator<Item = TypedDevice> + use<>> {
        let api_client = self.inner.join_url("api/v1/")?;

        Ok(self
            .inner
            .request::<ValueResponse<Vec<ConfiguredDevice<FallibleDeviceType>>>>(ActionParams {
                action: "management/v1/configureddevices",
                method: Method::Get,
                params: (),
            })
            .await?
            .value
            .into_iter()
            .filter_map(move |device| match device.ty {
                FallibleDeviceType::Known(device_type) => Some(
                    Arc::new(RawDeviceClient {
                        inner: api_client
                            .join_url(&format!(
                                "{device_type}/{device_number}/",
                                device_number = device.number
                            ))
                            .expect("internal error: failed to join device URL"),
                        name: device.name,
                        unique_id: device.unique_id,
                    })
                    .into_typed_client(device_type),
                ),
                FallibleDeviceType::Unknown(ty) => {
                    tracing::warn!(%ty, "Skipping device with unsupported type");
                    None
                }
            }))
    }

    /// Get general server information.
    pub async fn get_server_info(&self) -> eyre::Result<ServerInfo> {
        self.inner
            .request::<ValueResponse<ServerInfo>>(ActionParams {
                action: "management/v1/description",
                method: Method::Get,
                params: (),
            })
            .await
            .map(|value_response| value_response.value)
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use super::*;

    /// A server that leaves `ErrorNumber` and `ErrorMessage` out of its device responses still
    /// answers: a connect without them succeeds, and a read gives its value.
    #[cfg(feature = "safety_monitor")]
    #[tokio::test]
    async fn device_responses_without_error_fields_are_successes() -> eyre::Result<()> {
        use crate::api::TypedDevice;

        let app = axum::Router::new()
            .route(
                "/management/v1/configureddevices",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "ClientTransactionID": 1_u32,
                        "ServerTransactionID": 1_u32,
                        "Value": [{
                            "DeviceName": "Roof",
                            "DeviceType": "SafetyMonitor",
                            "DeviceNumber": 0_u32,
                            "UniqueID": "roof"
                        }]
                    }))
                }),
            )
            .route(
                "/api/v1/safetymonitor/0/connected",
                axum::routing::put(|| async {
                    axum::Json(serde_json::json!({
                        "ClientTransactionID": 2_u32,
                        "ServerTransactionID": 2_u32
                    }))
                }),
            )
            .route(
                "/api/v1/safetymonitor/0/issafe",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "Value": true,
                        "ClientTransactionID": 3_u32,
                        "ServerTransactionID": 3_u32
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let _server = tokio::spawn(axum::serve(listener, app).into_future());

        let client = Client::new(format!("http://{addr}/"))?;
        let devices: Vec<TypedDevice> = client.get_devices().await?.collect();
        let [TypedDevice::SafetyMonitor(monitor)] = devices.as_slice() else {
            eyre::bail!("expected the one listed safety monitor, got {devices:?}");
        };
        monitor.set_connected(true).await?;
        eyre::ensure!(
            monitor.is_safe().await?,
            "expected IsSafe true from the response's Value"
        );
        Ok(())
    }

    /// A device reply that carries a message without an error number is an error.
    #[cfg(feature = "safety_monitor")]
    #[tokio::test]
    async fn a_device_reply_with_a_message_and_no_number_is_an_error() -> eyre::Result<()> {
        use crate::api::TypedDevice;

        let app = axum::Router::new()
            .route(
                "/management/v1/configureddevices",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "Value": [{
                            "DeviceName": "Roof",
                            "DeviceType": "SafetyMonitor",
                            "DeviceNumber": 0_u32,
                            "UniqueID": "roof"
                        }]
                    }))
                }),
            )
            .route(
                "/api/v1/safetymonitor/0/connected",
                axum::routing::put(|| async {
                    axum::Json(serde_json::json!({
                        "ClientTransactionID": 2_u32,
                        "ServerTransactionID": 2_u32,
                        "ErrorMessage": "refused"
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let _server = tokio::spawn(axum::serve(listener, app).into_future());

        let client = Client::new(format!("http://{addr}/"))?;
        let devices: Vec<TypedDevice> = client.get_devices().await?.collect();
        let [TypedDevice::SafetyMonitor(monitor)] = devices.as_slice() else {
            eyre::bail!("expected the one listed safety monitor, got {devices:?}");
        };
        let Err(err) = monitor.set_connected(true).await else {
            eyre::bail!("a reply with a message and no number was read as a success");
        };
        eyre::ensure!(
            err.code == crate::ASCOMErrorCode::UNSPECIFIED && err.message == "refused",
            "expected UNSPECIFIED carrying the message, got {err:?}",
        );
        Ok(())
    }

    #[tokio::test]
    async fn new_with_client_uses_injected_http_client() -> eyre::Result<()> {
        let app = axum::Router::new().fallback(|req: axum::extract::Request| async move {
            let custom_value = req
                .headers()
                .get("X-Custom-Test")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();

            axum::Json(serde_json::json!({
                "ServerTransactionID": 1_u32,
                "ErrorNumber": 0_u32,
                "ErrorMessage": "",
                "Value": {
                    "ServerName": custom_value,
                    "Manufacturer": "test",
                    "ManufacturerVersion": "1.0",
                    "Location": "test"
                }
            }))
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let _server = tokio::spawn(axum::serve(listener, app).into_future());

        let mut headers = reqwest::header::HeaderMap::new();
        let _ = headers.insert("X-Custom-Test", "injected-client".parse()?);
        let custom = reqwest::Client::builder()
            .default_headers(headers)
            .build()?;

        let client = Client::new_with_client(format!("http://{addr}/"), custom)?;
        let info = client.get_server_info().await?;
        eyre::ensure!(
            &*info.server_name == "injected-client",
            "expected server to echo custom header, got {:?}",
            info.server_name,
        );
        Ok(())
    }

    /// A server may list a device's type in the lower-case path spelling rather
    /// than the `PascalCase` of the specification's examples; the listing still
    /// yields that device.
    #[cfg(feature = "camera")]
    #[tokio::test]
    async fn get_devices_accepts_a_lower_case_device_type() -> eyre::Result<()> {
        let app = axum::Router::new().route(
            "/management/v1/configureddevices",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "ServerTransactionID": 1_u32,
                    "ErrorNumber": 0_u32,
                    "ErrorMessage": "",
                    "Value": [{
                        "DeviceName": "Lower-case listing",
                        "DeviceType": "camera",
                        "DeviceNumber": 0_u32,
                        "UniqueID": "listed-in-lower-case"
                    }]
                }))
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let _server = tokio::spawn(axum::serve(listener, app).into_future());

        let client = Client::new(format!("http://{addr}/"))?;
        let devices: Vec<TypedDevice> = client.get_devices().await?.collect();
        let [TypedDevice::Camera(camera)] = devices.as_slice() else {
            eyre::bail!("expected the one listed camera, got {devices:?}");
        };
        eyre::ensure!(
            camera.unique_id() == "listed-in-lower-case",
            "bound another device: {camera:?}",
        );
        Ok(())
    }
}

#[cfg(all(test, feature = "server", feature = "safety_monitor"))]
mod setup_tests {
    use super::*;
    use crate::api::TypedDevice;

    /// The device's setup page is fetched from the path the Management API
    /// gives it, under the server's own path prefix.
    #[tokio::test]
    async fn a_device_client_fetches_the_setup_page_from_its_specified_path() -> eyre::Result<()> {
        let app = axum::Router::new()
            .route(
                "/observatory/management/v1/configureddevices",
                axum::routing::get(async || {
                    axum::Json(serde_json::json!({
                        "ServerTransactionID": 1_u32,
                        "ErrorNumber": 0_u32,
                        "ErrorMessage": "",
                        "Value": [{
                            "DeviceName": "Roof",
                            "DeviceType": "SafetyMonitor",
                            "DeviceNumber": 0_u32,
                            "UniqueID": "roof"
                        }]
                    }))
                }),
            )
            .route(
                "/observatory/setup/v1/safetymonitor/0/setup",
                axum::routing::get(async || axum::response::Html("<p>the page</p>")),
            )
            .fallback(async |req: axum::extract::Request| {
                (
                    http::StatusCode::NOT_FOUND,
                    format!("unexpected request for {}", req.uri()),
                )
            });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let _server = tokio::spawn(axum::serve(listener, app).into_future());

        let client = Client::new(format!("http://{addr}/observatory/"))?;
        let mut devices = client.get_devices().await?;
        let Some(TypedDevice::SafetyMonitor(roof)) = devices.next() else {
            eyre::bail!("expected the one safety monitor");
        };
        let page = roof.setup().await?;
        eyre::ensure!(page == "<p>the page</p>", "unexpected page: {page:?}");
        Ok(())
    }
}
