//! Maps: place geocoding and travel-time estimates.
//!
//! [`MapsClient`] talks to two keyless OpenStreetMap-compatible HTTP services
//! — a Nominatim-style geocoder and an OSRM-style router per travel mode —
//! whose endpoints come from [`MapsConfig`]. [`MapsLookupTool`] exposes the
//! two lookups to the harness as the `maps_lookup` tool: look up a place, or
//! estimate a journey (distance, travel time, and optionally when to leave).

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::config::MapsConfig;
use crate::tools::builtins::encode_path_segment;
use crate::tools::{Tool, ToolError, optional_str};

/// Tool name: geocode a place or estimate a journey.
pub const TOOL_MAPS_LOOKUP: &str = "maps_lookup";

/// Maximum characters of a place query accepted from the model.
const MAX_QUERY_CHARS: usize = 200;
/// Maximum geocoding matches returned.
const MAX_PLACES: usize = 3;
/// Maximum response body accepted from a maps service (bytes).
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

/// How the user travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TravelMode {
    /// On foot.
    Walk,
    /// By bicycle.
    Cycle,
    /// By car (default).
    Drive,
}

impl TravelMode {
    /// Parse a model-supplied mode (`walk`, `cycle`, `drive`; `walking` and
    /// `cycling` are accepted as aliases).
    pub fn parse(value: &str) -> Result<Self, ToolError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "walk" | "walking" | "foot" => Ok(Self::Walk),
            "cycle" | "cycling" | "bike" | "bicycle" => Ok(Self::Cycle),
            "drive" | "driving" | "car" => Ok(Self::Drive),
            other => Err(ToolError::InvalidArgs(format!(
                "unknown travel mode `{other}` (use walk, cycle, or drive)"
            ))),
        }
    }

    /// Human label used in tool output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Walk => "walking",
            Self::Cycle => "cycling",
            Self::Drive => "driving",
        }
    }

    /// The configured OSRM route endpoint for this mode.
    fn endpoint(self, config: &MapsConfig) -> &str {
        match self {
            Self::Walk => &config.walking_url,
            Self::Cycle => &config.cycling_url,
            Self::Drive => &config.driving_url,
        }
    }
}

/// A resolved place.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    /// Display name (a resolved `lat,lon` keeps the coordinates as its name).
    pub name: String,
    /// Latitude in degrees.
    pub lat: f64,
    /// Longitude in degrees.
    pub lon: f64,
}

/// A travel-time estimate between two resolved places.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteEstimate {
    /// Journey origin.
    pub from: Place,
    /// Journey destination.
    pub to: Place,
    /// Travel mode.
    pub mode: TravelMode,
    /// Distance in metres.
    pub distance_m: f64,
    /// Estimated travel time in seconds.
    pub duration_s: f64,
}

/// A client for the configured geocoder and route endpoints.
#[derive(Debug, Clone)]
pub struct MapsClient {
    http: reqwest::Client,
    config: MapsConfig,
}

impl MapsClient {
    /// Build a client from config with a bounded HTTP timeout.
    pub fn from_config(config: &MapsConfig) -> Result<Self, ToolError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs.clamp(1, 120)))
            .build()
            .map_err(|e| ToolError::Failed(format!("HTTP client build failed: {e}")))?;
        Ok(Self {
            http,
            config: config.clone(),
        })
    }

    /// Build a client over an existing HTTP client (tests, custom transports).
    pub fn with_http(config: &MapsConfig, http: reqwest::Client) -> Self {
        Self {
            http,
            config: config.clone(),
        }
    }

    /// Geocode `query`, returning at most [`MAX_PLACES`] matches best-first.
    pub async fn geocode(&self, query: &str) -> Result<Vec<Place>, ToolError> {
        let query = validate_query(query)?;
        let base = self.config.geocode_url.trim_end_matches('/');
        let url = format!(
            "{base}/search?q={}&format=jsonv2&limit={MAX_PLACES}",
            encode_path_segment(query)
        );
        let body = self.get_json(&url).await?;
        let items = body.as_array().cloned().unwrap_or_default();
        let places: Vec<Place> = items
            .iter()
            .filter_map(|item| {
                let lat = parse_coord(item.get("lat"), -90.0, 90.0)?;
                let lon = parse_coord(item.get("lon"), -180.0, 180.0)?;
                let name = item
                    .get("display_name")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("name").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .unwrap_or(query)
                    .to_string();
                Some(Place { name, lat, lon })
            })
            .take(MAX_PLACES)
            .collect();
        Ok(places)
    }

    /// Resolve one place: `lat,lon` coordinates pass through, anything else is
    /// geocoded and the best match is used.
    pub async fn resolve(&self, input: &str) -> Result<Place, ToolError> {
        let input = validate_query(input)?;
        if let Some(place) = parse_coordinates(input) {
            return Ok(place);
        }
        self.geocode(input)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| ToolError::Failed(format!("no place found for `{input}`")))
    }

    /// Estimate a journey between two place inputs (names, addresses, or
    /// `lat,lon` coordinates).
    pub async fn route(
        &self,
        from: &str,
        to: &str,
        mode: TravelMode,
    ) -> Result<RouteEstimate, ToolError> {
        let from = self.resolve(from).await?;
        let to = self.resolve(to).await?;
        let endpoint = mode.endpoint(&self.config).trim_end_matches('/');
        let url = format!(
            "{endpoint}/{},{};{},{}?overview=false",
            format_coord(from.lon),
            format_coord(from.lat),
            format_coord(to.lon),
            format_coord(to.lat)
        );
        let body = self.get_json(&url).await?;
        let code = body.get("code").and_then(Value::as_str).unwrap_or("Ok");
        let route = body
            .get("routes")
            .and_then(Value::as_array)
            .and_then(|routes| routes.first());
        let (Some(code), Some(route)) = (Some(code), route) else {
            return Err(ToolError::Failed(format!(
                "routing failed: {code}{}",
                body.get("message")
                    .and_then(Value::as_str)
                    .map(|m| format!(" ({m})"))
                    .unwrap_or_default()
            )));
        };
        if !code.eq_ignore_ascii_case("ok") {
            return Err(ToolError::Failed(format!("routing failed: {code}")));
        }
        let distance_m = route
            .get("distance")
            .and_then(Value::as_f64)
            .ok_or_else(|| ToolError::Failed("routing response had no distance".to_string()))?;
        let duration_s = route
            .get("duration")
            .and_then(Value::as_f64)
            .ok_or_else(|| ToolError::Failed("routing response had no duration".to_string()))?;
        Ok(RouteEstimate {
            from,
            to,
            mode,
            distance_m,
            duration_s,
        })
    }

    /// GET `url` and parse a bounded JSON body.
    async fn get_json(&self, url: &str) -> Result<Value, ToolError> {
        let response = self
            .http
            .get(url)
            .header(reqwest::header::USER_AGENT, &self.config.user_agent)
            .send()
            .await
            .map_err(|e| ToolError::Failed(format!("maps request failed: {e}")))?;
        let status = response.status();
        if let Some(len) = response.content_length() {
            if len as usize > MAX_RESPONSE_BYTES {
                return Err(ToolError::Failed(format!(
                    "maps response too large ({len} bytes)"
                )));
            }
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| ToolError::Failed(format!("reading maps response failed: {e}")))?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(ToolError::Failed(format!(
                "maps response too large ({} bytes)",
                bytes.len()
            )));
        }
        if !status.is_success() {
            let preview: String = String::from_utf8_lossy(&bytes).chars().take(200).collect();
            return Err(ToolError::Failed(format!(
                "maps service returned HTTP {status}: {preview}"
            )));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| ToolError::Failed(format!("invalid maps response: {e}")))
    }
}

fn validate_query(query: &str) -> Result<&str, ToolError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(ToolError::InvalidArgs("place query is empty".into()));
    }
    if trimmed.chars().count() > MAX_QUERY_CHARS {
        return Err(ToolError::InvalidArgs(format!(
            "place query is longer than {MAX_QUERY_CHARS} characters"
        )));
    }
    Ok(trimmed)
}

fn parse_coord(value: Option<&Value>, min: f64, max: f64) -> Option<f64> {
    let parsed = match value? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (parsed.is_finite() && (min..=max).contains(&parsed)).then_some(parsed)
}

/// Parse a `lat,lon` pair (the order the model and users write coordinates in).
fn parse_coordinates(input: &str) -> Option<Place> {
    let mut parts = input.split(',');
    let lat = parts.next()?.trim().parse::<f64>().ok()?;
    let lon = parts.next()?.trim().parse::<f64>().ok()?;
    if parts.next().is_some() || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon)
    {
        return None;
    }
    Some(Place {
        name: format!("{lat:.4},{lon:.4}"),
        lat,
        lon,
    })
}

fn format_coord(value: f64) -> String {
    format!("{value:.5}")
}

fn format_distance(metres: f64) -> String {
    if metres < 1000.0 {
        format!("{metres:.0} m")
    } else {
        format!("{:.1} km", metres / 1000.0)
    }
}

fn format_duration(seconds: f64) -> String {
    let minutes = (seconds / 60.0).round().max(1.0) as u64;
    if minutes < 60 {
        format!("{minutes} min")
    } else {
        format!("{} h {} min", minutes / 60, minutes % 60)
    }
}

/// The `maps_lookup` tool: geocode a place, or estimate a journey between two
/// places with an optional arrive-by / depart-at time.
pub struct MapsLookupTool {
    client: MapsClient,
}

impl MapsLookupTool {
    /// Build the tool from config.
    pub fn from_config(config: &MapsConfig) -> Result<Self, ToolError> {
        Ok(Self {
            client: MapsClient::from_config(config)?,
        })
    }

    /// Build the tool over an existing client.
    pub fn with_client(client: MapsClient) -> Self {
        Self { client }
    }
}

#[async_trait]
impl Tool for MapsLookupTool {
    fn name(&self) -> &str {
        TOOL_MAPS_LOOKUP
    }

    fn description(&self) -> &str {
        "Look up a place (geocode an address or place name) or estimate a journey (distance and travel time) between two places. Use `place` to find where something is; use `from` and `to` (place names, addresses, or `lat,lon`) with an optional `mode` (walk, cycle, drive) for travel times. Add `arrive_by` to get the time to leave for an appointment."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "place": { "type": "string", "description": "A place name or address to look up. Use alone." },
                "from": { "type": "string", "description": "Journey origin: place name, address, or `lat,lon`." },
                "to": { "type": "string", "description": "Journey destination: place name, address, or `lat,lon`." },
                "mode": { "type": "string", "enum": ["walk", "cycle", "drive"], "description": "Travel mode for a journey (default: drive)." },
                "arrive_by": { "type": "string", "description": "Optional arrival time in RFC 3339; returns the time to leave." },
                "depart_at": { "type": "string", "description": "Optional departure time in RFC 3339; returns the arrival time." }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let place = optional_str(&args, "place");
        let from = optional_str(&args, "from");
        let to = optional_str(&args, "to");
        match (place, from, to) {
            (Some(place), None, None) => {
                let places = self.client.geocode(&place).await?;
                if places.is_empty() {
                    return Ok(format!("No place found for `{place}`."));
                }
                let mut out = String::new();
                for (index, hit) in places.iter().enumerate() {
                    if index > 0 {
                        out.push('\n');
                    }
                    out.push_str(&format!(
                        "{}. {} ({:.4}, {:.4})",
                        index + 1,
                        hit.name,
                        hit.lat,
                        hit.lon
                    ));
                }
                Ok(out)
            }
            (None, Some(from), Some(to)) => {
                let mode = optional_str(&args, "mode")
                    .map(|raw| TravelMode::parse(&raw))
                    .transpose()?
                    .unwrap_or(TravelMode::Drive);
                let arrive_by = optional_time(&args, "arrive_by")?;
                let depart_at = optional_time(&args, "depart_at")?;
                if arrive_by.is_some() && depart_at.is_some() {
                    return Err(ToolError::InvalidArgs(
                        "give either `arrive_by` or `depart_at`, not both".into(),
                    ));
                }
                let estimate = self.client.route(&from, &to, mode).await?;
                let mut out = format!(
                    "{} from {} to {}: {}, {}.",
                    match mode {
                        TravelMode::Walk => "Walking",
                        TravelMode::Cycle => "Cycling",
                        TravelMode::Drive => "Driving",
                    },
                    estimate.from.name,
                    estimate.to.name,
                    format_distance(estimate.distance_m),
                    format_duration(estimate.duration_s)
                );
                // Round the travel time up to whole minutes so a leave-by time
                // is never optimistic.
                let travel =
                    chrono::Duration::minutes(((estimate.duration_s / 60.0).ceil() as i64).max(1));
                if let Some(arrive_by) = arrive_by {
                    out.push_str(&format!(
                        "\nLeave by {} to arrive by {}.",
                        (arrive_by - travel).to_rfc3339(),
                        arrive_by.to_rfc3339()
                    ));
                } else if let Some(depart_at) = depart_at {
                    out.push_str(&format!(
                        "\nLeaving at {} you arrive about {}.",
                        depart_at.to_rfc3339(),
                        (depart_at + travel).to_rfc3339()
                    ));
                }
                Ok(out)
            }
            (Some(_), _, _) => Err(ToolError::InvalidArgs(
                "use `place` alone, or `from` and `to` together".into(),
            )),
            (None, Some(_), None) | (None, None, Some(_)) => Err(ToolError::InvalidArgs(
                "give both `from` and `to` for a journey, or `place` for a lookup".into(),
            )),
            (None, None, None) => Err(ToolError::InvalidArgs(
                "give `place`, or `from` and `to`".into(),
            )),
        }
    }
}

fn optional_time(args: &Value, key: &str) -> Result<Option<DateTime<Utc>>, ToolError> {
    let Some(raw) = optional_str(args, key) else {
        return Ok(None);
    };
    DateTime::parse_from_rfc3339(&raw)
        .map(|value| Some(value.with_timezone(&Utc)))
        .map_err(|e| ToolError::InvalidArgs(format!("invalid `{key}`: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn config_for(server: &MockServer) -> MapsConfig {
        let base = server.uri();
        MapsConfig {
            geocode_url: base.clone(),
            driving_url: format!("{base}/routed-car/route/v1/driving"),
            cycling_url: format!("{base}/routed-bike/route/v1/bike"),
            walking_url: format!("{base}/routed-foot/route/v1/foot"),
            timeout_secs: 5,
            user_agent: "mimir-test".into(),
        }
    }

    fn client_for(server: &MockServer) -> MapsClient {
        MapsClient::with_http(&config_for(server), reqwest::Client::new())
    }

    #[tokio::test]
    async fn geocodes_and_formats_places() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param("q", "Lavender Hill, Clapham"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "lat": "51.4662098",
                    "lon": "-0.1520452",
                    "display_name": "Lavender Hill, Clapham Junction, London, England, SW11 5RN, United Kingdom"
                },
                {
                    "lat": "51.4660000",
                    "lon": "-0.1521000",
                    "display_name": "Lavender Hill, London Borough of Wandsworth"
                }
            ])))
            .mount(&server)
            .await;
        let tool = MapsLookupTool::with_client(client_for(&server));
        let out = tool
            .call(serde_json::json!({ "place": "Lavender Hill, Clapham" }))
            .await
            .unwrap();
        assert!(
            out.starts_with("1. Lavender Hill, Clapham Junction"),
            "{out}"
        );
        assert!(out.contains("(51.4662, -0.1520)"), "{out}");
        assert!(out.contains("2. Lavender Hill"), "{out}");
    }

    #[tokio::test]
    async fn estimates_a_journey_and_the_leave_by_time() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param("q", "Lavender Hill"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "lat": "51.4662", "lon": "-0.1520", "display_name": "Lavender Hill, Clapham Junction, London" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/routed-foot/route/v1/foot/-0.15200,51.46620;-0.13970,51.50100",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": "Ok",
                "routes": [{ "distance": 5019.7, "duration": 4015.6 }]
            })))
            .mount(&server)
            .await;
        let tool = MapsLookupTool::with_client(client_for(&server));
        let out = tool
            .call(serde_json::json!({
                "from": "Lavender Hill",
                "to": "51.5010,-0.1397",
                "mode": "walk",
                "arrive_by": "2026-12-22T17:00:00Z"
            }))
            .await
            .unwrap();
        assert!(out.starts_with("Walking from Lavender Hill, Clapham Junction, London to 51.5010,-0.1397: 5.0 km, 1 h 7 min."), "{out}");
        // 4015.6s is 67 minutes: leave by 15:53 UTC to arrive by 17:00.
        assert!(
            out.contains(
                "Leave by 2026-12-22T15:53:00+00:00 to arrive by 2026-12-22T17:00:00+00:00"
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn reports_routing_errors_and_missing_places() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param("q", "Nowhere"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param("q", "Atlantis"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "lat": "0.0", "lon": "0.0", "display_name": "Atlantis" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/routed-car/route/v1/driving/0.00000,0.00000;0.00000,0.00000",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": "NoRoute",
                "message": "Impossible route between points"
            })))
            .mount(&server)
            .await;
        let client = client_for(&server);
        let err = client.resolve("Nowhere").await.unwrap_err();
        assert!(
            err.to_string().contains("no place found for `Nowhere`"),
            "{err}"
        );
        let err = client
            .route("Atlantis", "Atlantis", TravelMode::Drive)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("routing failed: NoRoute"), "{err}");
    }

    #[tokio::test]
    async fn validates_arguments() {
        let server = MockServer::start().await;
        let tool = MapsLookupTool::with_client(client_for(&server));
        let err = tool.call(serde_json::json!({})).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        let err = tool
            .call(serde_json::json!({ "from": "a", "place": "b" }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        let err = tool
            .call(serde_json::json!({ "place": "x".repeat(201) }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        let err = TravelMode::parse("teleport").unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        assert_eq!(TravelMode::parse("walking").unwrap(), TravelMode::Walk);
        assert_eq!(TravelMode::parse("BIKE").unwrap(), TravelMode::Cycle);
        // Coordinates are parsed without a network call.
        let place = parse_coordinates("51.5010,-0.1397").unwrap();
        assert!((place.lat - 51.501).abs() < 1e-6 && (place.lon + 0.1397).abs() < 1e-6);
        assert!(parse_coordinates("91.0,0.0").is_none());
        assert!(parse_coordinates("not coords").is_none());
        assert_eq!(format_distance(480.0), "480 m");
        assert_eq!(format_distance(4789.9), "4.8 km");
        assert_eq!(format_duration(754.9), "13 min");
        assert_eq!(format_duration(4015.6), "1 h 7 min");
        assert_eq!(format_duration(5.0), "1 min");
    }
}
