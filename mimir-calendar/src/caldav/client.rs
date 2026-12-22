//! CalDAV transport verbs (PROPFIND, sync-collection REPORT, PUT, DELETE).

use std::time::Duration;

use crate::CalendarError;
use crate::caldav::xml::xml_escape;
use crate::caldav::{
    PutEventResult, SyncCollectionResult, parse_resourcetype_is_calendar, parse_sync_collection,
    propfind_method, report_method,
};

/// CalDAV credentials.
#[derive(Debug, Clone)]
pub enum CalDavAuth {
    /// HTTP Basic auth (app-specific password: iCloud, Fastmail, Nextcloud).
    Basic {
        /// Account username / email.
        username: String,
        /// App-specific password.
        password: String,
    },
    /// OAuth 2.0 bearer token.
    Bearer {
        /// Short-lived access token.
        token: String,
    },
}

/// A minimal CalDAV client over the workspace `reqwest` client.
pub struct CalDavClient {
    http: reqwest::Client,
    auth: CalDavAuth,
}

impl CalDavClient {
    /// Build a client over the supplied HTTP client and credentials.
    pub fn new(http: reqwest::Client, auth: CalDavAuth) -> Self {
        Self { http, auth }
    }

    /// Build a client with a default 30-second HTTP backend.
    pub fn with_default_http(auth: CalDavAuth) -> Result<Self, CalendarError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| CalendarError::Config(format!("HTTP client build failed: {e}")))?;
        Ok(Self::new(http, auth))
    }

    fn authed(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth {
            CalDavAuth::Basic { username, password } => {
                builder.basic_auth(username, Some(password))
            }
            CalDavAuth::Bearer { token } => builder.bearer_auth(token),
        }
    }

    /// PROPFIND (Depth 0) requesting `resourcetype`; returns whether the URL is
    /// a CalDAV calendar collection.
    pub async fn is_calendar(&self, calendar_url: &str) -> Result<bool, CalendarError> {
        let body = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<d:propfind xmlns:d=\"DAV:\">\n  <d:prop>\n    <d:resourcetype/>\n  </d:prop>\n</d:propfind>";
        let resp = self
            .authed(self.http.request(propfind_method(), calendar_url))
            .header("Depth", "0")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/xml; charset=utf-8",
            )
            .body(body)
            .send()
            .await
            .map_err(|e| CalendarError::Network(e.to_string()))?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(CalendarError::NotAuthenticated);
        }
        if !status.is_success() && status.as_u16() != 207 {
            return Err(CalendarError::Other(format!(
                "PROPFIND failed: HTTP {status}"
            )));
        }
        let text = resp
            .text()
            .await
            .map_err(|e| CalendarError::Network(e.to_string()))?;
        Ok(parse_resourcetype_is_calendar(&text))
    }

    /// sync-collection REPORT. `sync_token = None` performs a full sync and
    /// yields the initial token; `Some(token)` performs an incremental sync.
    pub async fn sync_collection(
        &self,
        calendar_url: &str,
        sync_token: Option<&str>,
    ) -> Result<SyncCollectionResult, CalendarError> {
        let token_element = match sync_token {
            Some(t) => format!("<d:sync-token>{}</d:sync-token>", xml_escape(t)),
            None => "<d:sync-token/>".to_string(),
        };
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<d:sync-collection xmlns:d=\"DAV:\" xmlns:cal=\"urn:ietf:params:xml:ns:caldav\">\n  \
{token_element}\n  <d:sync-level>1</d:sync-level>\n  <d:prop>\n    <d:getetag/>\n    <cal:calendar-data/>\n  </d:prop>\n\
</d:sync-collection>"
        );
        let resp = self
            .authed(self.http.request(report_method(), calendar_url))
            .header("Depth", "1")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/xml; charset=utf-8",
            )
            .body(body)
            .send()
            .await
            .map_err(|e| CalendarError::Network(e.to_string()))?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(CalendarError::NotAuthenticated);
        }
        // RFC 6578 §6.5: a truncated result set is signalled with HTTP 507
        // carrying a partial multistatus body plus an advancing sync-token.
        if !status.is_success() && status.as_u16() != 207 && status.as_u16() != 507 {
            return Err(CalendarError::Other(format!(
                "sync-collection REPORT failed: HTTP {status}"
            )));
        }
        let text = resp
            .text()
            .await
            .map_err(|e| CalendarError::Network(e.to_string()))?;
        parse_sync_collection(&text)
    }

    /// Create or update a VEVENT via CalDAV `PUT`.
    ///
    /// `etag` is `Some` for an update (sent as `If-Match`) and `None` for a
    /// create (sent with `If-None-Match: *`).
    pub async fn put_event(
        &self,
        href: &str,
        ical: &str,
        etag: Option<&str>,
    ) -> Result<PutEventResult, CalendarError> {
        let mut builder = self
            .authed(self.http.request(reqwest::Method::PUT, href))
            .header(
                reqwest::header::CONTENT_TYPE,
                "text/calendar; charset=utf-8",
            )
            .body(ical.to_string());
        match etag {
            Some(tag) => builder = builder.header(reqwest::header::IF_MATCH, tag),
            None => builder = builder.header(reqwest::header::IF_NONE_MATCH, "*"),
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| CalendarError::Network(e.to_string()))?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(CalendarError::NotAuthenticated);
        }
        if status == reqwest::StatusCode::PRECONDITION_FAILED {
            return Err(CalendarError::PreconditionFailed);
        }
        if !status.is_success() {
            return Err(CalendarError::Other(format!(
                "PUT event failed: HTTP {status}"
            )));
        }
        let new_etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Ok(PutEventResult {
            href: href.to_string(),
            etag: new_etag,
        })
    }

    /// Delete a VEVENT via CalDAV `DELETE`. A 404 is treated as success.
    pub async fn delete_event(&self, href: &str, etag: Option<&str>) -> Result<(), CalendarError> {
        let mut builder = self.authed(self.http.request(reqwest::Method::DELETE, href));
        if let Some(tag) = etag {
            builder = builder.header(reqwest::header::IF_MATCH, tag);
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| CalendarError::Network(e.to_string()))?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(CalendarError::NotAuthenticated);
        }
        if status == reqwest::StatusCode::PRECONDITION_FAILED {
            return Err(CalendarError::Other(format!(
                "DELETE precondition failed (etag mismatch): HTTP {status}"
            )));
        }
        if !status.is_success() && status != reqwest::StatusCode::NOT_FOUND {
            return Err(CalendarError::Other(format!(
                "DELETE event failed: HTTP {status}"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn basic_client() -> CalDavClient {
        CalDavClient::with_default_http(CalDavAuth::Basic {
            username: "me@example.com".into(),
            password: "app-password".into(),
        })
        .unwrap()
    }

    #[tokio::test]
    async fn sync_collection_posts_report_and_parses_response() {
        let server = MockServer::start().await;
        let body = r#"<d:multistatus xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav">
  <d:response>
    <d:href>/cal/ev1.ics</d:href>
    <d:propstat><d:prop>
      <d:getetag>"etag-1"</d:getetag>
      <cal:calendar-data>BEGIN:VCALENDAR
BEGIN:VEVENT
UID:e1
SUMMARY:Meeting
DTSTART:20261220T090000Z
END:VEVENT
END:VCALENDAR</cal:calendar-data>
    </d:prop></d:propstat>
  </d:response>
  <d:sync-token>tok-1</d:sync-token>
</d:multistatus>"#;
        Mock::given(method("REPORT"))
            .and(path("/cal/"))
            .and(header("content-type", "application/xml; charset=utf-8"))
            .respond_with(ResponseTemplate::new(207).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;

        let client = basic_client();
        let url = format!("{}/cal/", server.uri());
        let result = client.sync_collection(&url, None).await.unwrap();
        assert_eq!(result.new_sync_token.as_deref(), Some("tok-1"));
        assert_eq!(result.changed.len(), 1);
        assert_eq!(result.changed[0].href, "/cal/ev1.ics");
    }

    #[tokio::test]
    async fn unauthorized_maps_to_not_authenticated() {
        let server = MockServer::start().await;
        Mock::given(method("PROPFIND"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let client = basic_client();
        let err = client
            .is_calendar(&format!("{}/cal/", server.uri()))
            .await
            .unwrap_err();
        assert!(matches!(err, CalendarError::NotAuthenticated));
    }

    #[tokio::test]
    async fn put_event_sends_if_none_match_for_create() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/cal/new.ics"))
            .and(header("If-None-Match", "*"))
            .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"etag-new\""))
            .expect(1)
            .mount(&server)
            .await;
        let client = basic_client();
        let result = client
            .put_event(
                &format!("{}/cal/new.ics", server.uri()),
                "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n",
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.etag.as_deref(), Some("\"etag-new\""));
    }

    #[tokio::test]
    async fn put_event_reports_a_412_precondition_as_precondition_failed() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/cal/taken.ics"))
            .respond_with(ResponseTemplate::new(412))
            .expect(1)
            .mount(&server)
            .await;
        let client = basic_client();
        let err = client
            .put_event(
                &format!("{}/cal/taken.ics", server.uri()),
                "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n",
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CalendarError::PreconditionFailed), "{err:?}");
    }
}
