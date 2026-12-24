//! A Flight SQL client over the generated Flight service, for tests that need the individual RPCs.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use arrow_array::RecordBatch;
use arrow_flight::decode::FlightRecordBatchStream;
use arrow_flight::error::FlightError;
use arrow_flight::flight_service_client::FlightServiceClient;
use arrow_flight::sql::{CommandStatementQuery, CommandStatementUpdate, ProstMessageExt};
use arrow_flight::{Action, FlightDescriptor, FlightInfo, HandshakeRequest, Ticket};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use futures::{TryStreamExt, stream};
use prost::Message;
use serde_json::Value;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Request, Status};

#[derive(Clone)]
pub struct Client {
    inner: FlightServiceClient<Channel>,
    authorization: Option<String>,
    timeout: Duration,
}

/// Where a TLS client connects and which certificate and name it expects there.
pub struct Tls<'a> {
    pub address: String,
    pub certificate: &'a str,
    pub name: &'a str,
}

impl Client {
    pub async fn connect(address: &str) -> Result<Self> {
        let channel = Endpoint::from_shared(format!("http://{address}"))?
            .connect()
            .await?;
        Ok(Self::new(channel))
    }

    /// The connection is made by the first call, so a listener may take its time to appear.
    pub fn connect_tls(tls: &Tls) -> Result<Self> {
        let config = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(tls.certificate))
            .domain_name(tls.name);
        let channel = Endpoint::from_shared(format!("https://{}", tls.address))?
            .tls_config(config)?
            .connect_lazy();
        Ok(Self::new(channel))
    }

    fn new(channel: Channel) -> Self {
        Self {
            inner: FlightServiceClient::new(channel).max_decoding_message_size(usize::MAX),
            authorization: None,
            timeout: Duration::from_secs(30),
        }
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn bearer(mut self, token: &str) -> Self {
        self.authorization = Some(format!("Bearer {token}"));
        self
    }

    /// Use the session another client opened.
    pub fn session_of(mut self, other: &Self) -> Self {
        self.authorization.clone_from(&other.authorization);
        self
    }

    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        request.set_timeout(self.timeout);
        if let Some(authorization) = &self.authorization {
            let value = authorization.parse().expect("an ASCII credential");
            request.metadata_mut().insert("authorization", value);
        }
        request
    }

    /// Exchange a password for a session token.
    pub async fn authenticate(&mut self, user: &str, password: &str) -> Result<(), Status> {
        let mut request = Request::new(stream::iter([HandshakeRequest::default()]));
        request.set_timeout(self.timeout);
        let credential = BASE64_STANDARD.encode(format!("{user}:{password}"));
        request.metadata_mut().insert(
            "authorization",
            format!("Basic {credential}").parse().expect("ASCII"),
        );
        let response = self.inner.handshake(request).await?;
        let token = response
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| Status::internal("the handshake returned no token"))?
            .to_owned();
        response.into_inner().try_collect::<Vec<_>>().await?;
        self.authorization = Some(token);
        Ok(())
    }

    pub async fn info(&mut self, command: &impl ProstMessageExt) -> Result<FlightInfo, Status> {
        let request = self.request(descriptor(command));
        Ok(self.inner.get_flight_info(request).await?.into_inner())
    }

    pub async fn schema(
        &mut self,
        command: &impl ProstMessageExt,
    ) -> Result<arrow_schema::Schema, FlightError> {
        let request = self.request(descriptor(command));
        let result = self.inner.get_schema(request).await?.into_inner();
        Ok((&result).try_into()?)
    }

    pub async fn stream(&mut self, info: &FlightInfo) -> Result<FlightRecordBatchStream, Status> {
        let ticket = info
            .endpoint
            .first()
            .and_then(|endpoint| endpoint.ticket.clone())
            .ok_or_else(|| Status::internal("the flight has no ticket"))?;
        self.get(ticket).await
    }

    pub async fn get(&mut self, ticket: Ticket) -> Result<FlightRecordBatchStream, Status> {
        let request = self.request(ticket);
        let stream = self.inner.do_get(request).await?.into_inner();
        Ok(FlightRecordBatchStream::new_from_flight_data(
            stream.map_err(Into::into),
        ))
    }

    pub async fn query(&mut self, sql: &str) -> Result<Vec<Value>, FlightError> {
        let info = self.info(&query(sql)).await?;
        let mut batches = Vec::new();
        for endpoint in info.endpoint {
            let ticket = endpoint
                .ticket
                .ok_or_else(|| Status::internal("the endpoint has no ticket"))?;
            batches.extend(self.get(ticket).await?.try_collect::<Vec<_>>().await?);
        }
        Ok(rows(&batches)?)
    }

    pub async fn execute(&mut self, sql: &str) -> Result<(), Status> {
        let command = CommandStatementUpdate {
            query: sql.to_owned(),
            transaction_id: None,
        };
        let data = arrow_flight::FlightData {
            flight_descriptor: Some(descriptor(&command)),
            ..Default::default()
        };
        let request = self.request(stream::iter([data]));
        let results = self.inner.do_put(request).await?.into_inner();
        results.try_collect::<Vec<_>>().await?;
        Ok(())
    }

    pub async fn action(&mut self, name: &str, body: Vec<u8>) -> Result<Vec<Vec<u8>>, Status> {
        let request = self.request(Action {
            r#type: name.to_owned(),
            body: body.into(),
        });
        let results = self.inner.do_action(request).await?.into_inner();
        results
            .map_ok(|result| result.body.to_vec())
            .try_collect()
            .await
    }

    pub async fn close_session(&mut self) -> Result<()> {
        let results = self.action("CloseSession", Vec::new()).await?;
        // CloseSessionResult.status = CLOSED
        ensure!(
            results == [b"\x08\x01"],
            "CloseSession returned {results:?}"
        );
        Ok(())
    }

    pub async fn list_flights(&mut self) -> Result<(), Status> {
        let request = self.request(arrow_flight::Criteria::default());
        let flights = self.inner.list_flights(request).await?.into_inner();
        flights.try_collect::<Vec<_>>().await?;
        Ok(())
    }
}

pub fn query(sql: &str) -> CommandStatementQuery {
    CommandStatementQuery {
        query: sql.to_owned(),
        transaction_id: None,
    }
}

fn descriptor(command: &impl ProstMessageExt) -> FlightDescriptor {
    FlightDescriptor::new_cmd(command.as_any().encode_to_vec())
}

/// Rows as JSON objects, with nulls written out.
pub fn rows(batches: &[RecordBatch]) -> Result<Vec<Value>, arrow_schema::ArrowError> {
    let mut writer = arrow_json::WriterBuilder::new()
        .with_explicit_nulls(true)
        .build::<_, arrow_json::writer::JsonArray>(Vec::new());
    writer.write_batches(&batches.iter().collect::<Vec<_>>())?;
    writer.finish()?;
    let json = writer.into_inner();
    if json.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_slice(&json)
        .map_err(|error| arrow_schema::ArrowError::JsonError(error.to_string()))
}

/// The gRPC status behind an error from a query.
pub fn status(error: &FlightError) -> Option<&Status> {
    match error {
        FlightError::Tonic(status) => Some(status),
        _ => None,
    }
}

/// The server's error for a query that has to fail.
pub async fn error(client: &mut Client, sql: &str) -> Result<(Code, String)> {
    match client.query(sql).await {
        Ok(rows) => anyhow::bail!("expected an error from {sql}, got {rows:?}"),
        Err(error) => {
            let status = status(&error)
                .with_context(|| format!("expected a Flight status from {sql}, got {error}"))?;
            Ok((status.code(), status.message().to_owned()))
        }
    }
}
