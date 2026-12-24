//! Blocking client for the U.S. Bureau of Economic Analysis APIs and public files.
//!
//! The crate owns HTTP access, retry, response decoding, and optional caller-owned
//! disk caching. It has no dependency on application or repository crates.

use calamine::{open_workbook_from_rs, Data, Reader, Xlsx};
use reqwest::StatusCode;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::time::Duration;
use thiserror::Error;

/// Environment variable used by [`Client::from_env`].
pub const API_KEY_ENV: &str = "BEA_API_KEY";
const API_URL: &str = "https://apps.bea.gov/api/data/";
const MAX_WORKBOOK_BYTES: u64 = 2_000_000;
const MAX_ATTEMPTS: u32 = 5;
/// How long a cached response answers. BEA revises and extends its tables at each
/// release, so a response kept without limit froze every value at its first read.
const CACHE_MAX_AGE: Duration = Duration::from_hours(24);
const RETRY_BASE_MS: u64 = 1_000;
const RETRY_MAX_MS: u64 = 10_000;
/// Official BEA GDP/GDI estimate-vintage archive.
pub const GDP_VINTAGE_URL: &str = "https://apps.bea.gov/national/xls/gdp-gdi-vintage-history.xlsx";
/// Official BEA release dates for major economic publications.
pub const RELEASE_DATES_URL: &str = "https://apps.bea.gov/API/signup/release_dates.json";
const MAX_RELEASE_BYTES: u64 = 2_000_000;

/// Errors returned while requesting or decoding BEA data.
#[derive(Debug, Error)]
pub enum Error {
    /// No API key was supplied or found in the environment.
    #[error("BEA API key is missing; pass it to Client::new or set {API_KEY_ENV}")]
    MissingKey,
    /// HTTP transport failed after retries.
    #[error("BEA request failed: {0}")]
    Transport(#[from] reqwest::Error),
    /// BEA returned an unsuccessful HTTP status after retries.
    #[error("BEA returned HTTP status {0}")]
    HttpStatus(StatusCode),
    /// Response JSON could not be decoded.
    #[error("BEA response JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    /// The BEA response has an error or lacks a matching observation.
    #[error("invalid BEA response: {0}")]
    Response(&'static str),
    /// BEA returned a structured API error. The serialized error object is
    /// retained so callers can distinguish an unsupported geography from a
    /// missing or transient credential without exposing the request URL.
    #[error("BEA API error response: {0}")]
    ApiResponse(String),
    /// BEA withheld the requested cell or marked it as not available.
    #[error("BEA data cell is unavailable: {0}")]
    Unavailable(&'static str),
    /// A caller-supplied cache could not be read or written.
    #[error("BEA cache I/O failed: {0}")]
    Cache(#[from] std::io::Error),
}

/// Result type used by this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// One decoded Regional API observation.
#[derive(Clone, Debug, PartialEq)]
pub struct Observation {
    /// BEA numeric data value.
    pub value: f64,
    /// Observation period returned by BEA.
    pub year: String,
    /// Public API URL with the credential removed.
    pub source_url: String,
}

/// One decoded observation selected by a BEA geography code.
#[derive(Clone, Debug, PartialEq)]
pub struct GeographicObservation {
    /// BEA's stable `GeoFips` identifier.
    pub geo_fips: String,
    /// BEA numeric data value.
    pub value: f64,
    /// Observation period returned by BEA.
    pub year: String,
    /// Public API URL with the credential removed.
    pub source_url: String,
}

/// One reported GDP or GDI statistic for a quarter and publication vintage.
#[derive(Clone, Debug, PartialEq)]
pub struct VintageObservation {
    /// Quarter whose estimate is reported, such as `2026Q2`.
    pub quarter: String,
    /// BEA estimate label, such as `Advance`, `Second`, or `Third`.
    pub vintage: String,
    /// Statistic name, including a distinction between levels and growth rates.
    pub statistic: String,
    /// Reported numeric value.
    pub value: f64,
    /// Unit copied from the workbook's statistic headers.
    pub unit: String,
    /// Release date when the workbook contains an unambiguous date; otherwise unknown.
    pub release_date: Option<String>,
    /// Public workbook URL.
    pub source_url: String,
}

/// One dated publication in BEA's release calendar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseDate {
    /// BEA publication or release title.
    pub release: String,
    /// Scheduled release timestamp, as published by BEA.
    pub release_date: String,
}

/// Blocking BEA Regional API client with caller-controlled cache and retry.
#[derive(Clone, Debug)]
pub struct Client {
    api_key: Option<String>,
    cache_dir: Option<PathBuf>,
    http: reqwest::blocking::Client,
    api_url: String,
    max_attempts: u32,
}

impl Client {
    /// Creates a keyless client for BEA's public workbooks and release calendar.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Transport`] if the HTTP client cannot be initialized.
    pub fn keyless() -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self {
            api_key: None,
            cache_dir: None,
            http,
            api_url: API_URL.to_owned(),
            max_attempts: MAX_ATTEMPTS,
        })
    }

    /// Creates a client using the supplied API key and no disk cache.
    ///
    /// Use [`Client::with_cache_dir`] to enable an optional caller-supplied cache.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingKey`] for an empty key or [`Error::Transport`] if
    /// the HTTP client cannot be initialized.
    pub fn new(api_key: impl Into<String>) -> Result<Self> {
        let api_key = api_key.into();
        if api_key.trim().is_empty() {
            return Err(Error::MissingKey);
        }
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self {
            api_key: Some(api_key),
            cache_dir: None,
            http,
            api_url: API_URL.to_owned(),
            max_attempts: MAX_ATTEMPTS,
        })
    }

    /// Creates a client using the key in [`API_KEY_ENV`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingKey`] if the environment variable is absent or empty.
    pub fn from_env() -> Result<Self> {
        let key = std::env::var(API_KEY_ENV).map_err(|_| Error::MissingKey)?;
        Self::new(key)
    }

    /// Sets the directory used for content-addressed raw response caching.
    #[must_use]
    pub fn with_cache_dir(mut self, cache_dir: impl Into<PathBuf>) -> Self {
        self.cache_dir = Some(cache_dir.into());
        self
    }

    #[cfg(test)]
    fn with_api_url(mut self, api_url: impl Into<String>) -> Self {
        self.api_url = api_url.into();
        self
    }

    /// Requests and decodes the latest matching row from a Regional API table.
    ///
    /// `table`, `line_code`, `geo_fips`, and `year` map to BEA's `TableName`,
    /// `LineCode`, `GeoFips`, and `Year` request parameters. Cache files contain
    /// raw API responses and are named using a hash that excludes the API key.
    ///
    /// # Errors
    ///
    /// Returns an error for transport, HTTP, cache, decoding, or BEA response failures.
    pub fn get_data(
        &self,
        table: &str,
        line_code: &str,
        geo_fips: &str,
        year: &str,
    ) -> Result<Observation> {
        self.get_data_for_geo(table, line_code, geo_fips, geo_fips, year)
    }

    /// Requests a table using one geography selector and selects the returned
    /// observation by its `GeoFips` code. BEA's county-area tables use the
    /// special `MSA` selector for metro data rather than accepting an MSA code
    /// as the request's `GeoFips` value.
    ///
    /// # Errors
    ///
    /// Returns an error for transport, HTTP, cache, decoding, BEA response, or
    /// unavailable-cell failures.
    pub fn get_data_for_geo(
        &self,
        table: &str,
        line_code: &str,
        geo_selector: &str,
        target_geo_fips: &str,
        year: &str,
    ) -> Result<Observation> {
        let observations = self.get_data_for_geographies(
            table,
            line_code,
            geo_selector,
            &[target_geo_fips.to_owned()],
            year,
        )?;
        let observation = observations
            .into_iter()
            .next()
            .ok_or(Error::Response("BEA returned no matching observations"))?;
        Ok(Observation {
            value: observation.value,
            year: observation.year,
            source_url: observation.source_url,
        })
    }

    /// Requests one line for several stable `GeoFips` identifiers at once.
    ///
    /// The selector may be `COUNTY` to retrieve county rows for an aggregate;
    /// rows are filtered by `GeoFips`, never by the display label.
    ///
    /// # Errors
    ///
    /// Returns an error for transport, HTTP, cache, decoding, BEA response, or
    /// unavailable-cell failures.
    pub fn get_data_for_geographies(
        &self,
        table: &str,
        line_code: &str,
        geo_selector: &str,
        target_geo_fips: &[String],
        year: &str,
    ) -> Result<Vec<GeographicObservation>> {
        let api_key = self.api_key.as_deref().ok_or(Error::MissingKey)?;
        let mut url =
            reqwest::Url::parse(&self.api_url).map_err(|_| Error::Response("invalid API URL"))?;
        url.query_pairs_mut()
            .append_pair("UserID", api_key)
            .append_pair("method", "GetData")
            .append_pair("datasetname", "Regional")
            .append_pair("TableName", table)
            .append_pair("LineCode", line_code)
            .append_pair("GeoFips", geo_selector)
            .append_pair("Year", year)
            .append_pair("ResultFormat", "JSON");
        let source_url = safe_url(&url);
        let raw = self.cached_response(&url, &source_url)?;
        decode_observations_for_geos(&raw, line_code, Some(target_geo_fips)).map(|rows| {
            rows.into_iter()
                .map(|(geo_fips, value, year)| GeographicObservation {
                    geo_fips,
                    value,
                    year,
                    source_url: source_url.clone(),
                })
                .collect()
        })
    }

    /// Requests one line for every geography a selector names (`COUNTY`,
    /// `STATE`) in one call: each `GeoFips` row's latest value,
    /// `None` for a disclosure-suppressed or unavailable cell, and the
    /// key-free source URL.
    ///
    /// # Errors
    ///
    /// Returns an error for transport, HTTP, cache, decoding or BEA response
    /// failures; one place's suppressed cell is not an error.
    pub fn get_data_all(
        &self,
        table: &str,
        line_code: &str,
        geo_selector: &str,
        year: &str,
    ) -> Result<(Vec<AllObservation>, String)> {
        let api_key = self.api_key.as_deref().ok_or(Error::MissingKey)?;
        let mut url =
            reqwest::Url::parse(&self.api_url).map_err(|_| Error::Response("invalid API URL"))?;
        url.query_pairs_mut()
            .append_pair("UserID", api_key)
            .append_pair("method", "GetData")
            .append_pair("datasetname", "Regional")
            .append_pair("TableName", table)
            .append_pair("LineCode", line_code)
            .append_pair("GeoFips", geo_selector)
            .append_pair("Year", year)
            .append_pair("ResultFormat", "JSON");
        let source_url = safe_url(&url);
        let raw = self.cached_response(&url, &source_url)?;
        Ok((decode_all_observations(&raw, line_code)?, source_url))
    }

    fn cached_response(&self, url: &reqwest::Url, source_url: &str) -> Result<Vec<u8>> {
        let Some(path) = self.cache_path(source_url) else {
            return self.download(url);
        };
        if let Some(bytes) = read_fresh(&path, std::time::SystemTime::now())? {
            return Ok(bytes);
        }
        let bytes = self.download(url)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, &bytes)?;
        Ok(bytes)
    }

    /// Returns the valid `GeoFips` values for a Regional table and line.
    ///
    /// This is the metadata probe documented by BEA for deciding whether a
    /// table supports a metropolitan selector. It deliberately returns the
    /// API's `Key` values, never display labels, because geography joins are
    /// code-based throughout this crate.
    ///
    /// # Errors
    ///
    /// Returns an error for transport, HTTP, cache, decoding, or BEA response
    /// failures.
    pub fn get_parameter_values_filtered(
        &self,
        table: &str,
        line_code: &str,
    ) -> Result<Vec<String>> {
        let api_key = self.api_key.as_deref().ok_or(Error::MissingKey)?;
        let mut url =
            reqwest::Url::parse(&self.api_url).map_err(|_| Error::Response("invalid API URL"))?;
        url.query_pairs_mut()
            .append_pair("UserID", api_key)
            .append_pair("method", "GetParameterValuesFiltered")
            .append_pair("datasetname", "Regional")
            .append_pair("TargetParameter", "GeoFips")
            .append_pair("TableName", table)
            .append_pair("LineCode", line_code)
            .append_pair("ResultFormat", "JSON");
        let raw = self.download(&url)?;
        let response: Value = serde_json::from_slice(&raw)?;
        if let Some(error) = api_error(&response) {
            return Err(Error::ApiResponse(error));
        }
        decode_parameter_values(&response)
    }

    /// Downloads and parses BEA's national quarterly GDP/GDI vintage workbook.
    ///
    /// The workbook is streamed into a bounded in-memory response and discarded after
    /// filtering. No archive or cache is written to disk.
    ///
    /// # Errors
    ///
    /// Returns an error if transport, HTTP status, or workbook decoding fails.
    pub fn get_gdp_vintage_history(&self) -> Result<Vec<VintageObservation>> {
        let url = reqwest::Url::parse(GDP_VINTAGE_URL)
            .map_err(|_| Error::Response("invalid GDP vintage URL"))?;
        let response = self.http.get(url).send()?;
        if !response.status().is_success() {
            return Err(Error::HttpStatus(response.status()));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_WORKBOOK_BYTES)
        {
            return Err(Error::Response("GDP vintage workbook exceeds size limit"));
        }
        let mut bytes = Vec::new();
        response
            .take(MAX_WORKBOOK_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_WORKBOOK_BYTES {
            return Err(Error::Response("GDP vintage workbook exceeds size limit"));
        }
        decode_gdp_vintage_history(&bytes)
    }

    /// Downloads BEA's public machine-readable release calendar.
    ///
    /// The JSON endpoint is keyless and returns scheduled dates and times for
    /// named publications. The response is bounded and not persisted.
    ///
    /// # Errors
    ///
    /// Returns an error for transport, HTTP status, oversized, or malformed responses.
    pub fn get_release_schedule(&self) -> Result<Vec<ReleaseDate>> {
        let url = reqwest::Url::parse(RELEASE_DATES_URL)
            .map_err(|_| Error::Response("invalid release schedule URL"))?;
        let response = self.http.get(url).send()?;
        if !response.status().is_success() {
            return Err(Error::HttpStatus(response.status()));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RELEASE_BYTES)
        {
            return Err(Error::Response("release schedule exceeds size limit"));
        }
        let mut bytes = Vec::new();
        response
            .take(MAX_RELEASE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RELEASE_BYTES {
            return Err(Error::Response("release schedule exceeds size limit"));
        }
        decode_release_schedule(&bytes)
    }

    fn cache_path(&self, source_url: &str) -> Option<PathBuf> {
        self.cache_dir.as_ref().map(|root| {
            let hash = format!("{:x}", Sha256::digest(source_url.as_bytes()));
            root.join(format!("{hash}.json"))
        })
    }

    fn download(&self, url: &reqwest::Url) -> Result<Vec<u8>> {
        self.download_with(url, &mut |delay| std::thread::sleep(delay))
    }

    fn download_with(
        &self,
        url: &reqwest::Url,
        sleep: &mut impl FnMut(Duration),
    ) -> Result<Vec<u8>> {
        for attempt in 0..self.max_attempts {
            match self.http.get(url.clone()).send() {
                Ok(response) if response.status().is_success() => match response.bytes() {
                    Ok(bytes) => return Ok(bytes.to_vec()),
                    Err(error) if attempt + 1 == self.max_attempts => {
                        return Err(Error::Transport(error));
                    }
                    Err(_) => {}
                },
                Ok(response) => {
                    let status = response.status();
                    if !retryable(status) || attempt + 1 == self.max_attempts {
                        return Err(Error::HttpStatus(status));
                    }
                }
                Err(error) => {
                    let retryable = error.is_timeout() || error.is_connect() || error.is_request();
                    if !retryable || attempt + 1 == self.max_attempts {
                        return Err(Error::Transport(error));
                    }
                }
            }
            sleep(retry_delay(attempt));
        }
        Err(Error::Response("retry loop ended unexpectedly"))
    }
}

fn decode_release_schedule(bytes: &[u8]) -> Result<Vec<ReleaseDate>> {
    let response: Value = serde_json::from_slice(bytes)?;
    let releases = response
        .as_object()
        .ok_or(Error::Response("release schedule must be an object"))?;
    let mut rows = Vec::new();
    for (release, details) in releases {
        if release == "file_last_updated" {
            continue;
        }
        let dates = details
            .get("release_dates")
            .and_then(Value::as_array)
            .ok_or(Error::Response("release_dates must be an array"))?;
        for date in dates {
            let date = date
                .as_str()
                .filter(|value| is_rfc3339_timestamp(value))
                .ok_or(Error::Response("release date must be an RFC3339 timestamp"))?;
            rows.push(ReleaseDate {
                release: release.clone(),
                release_date: date.to_owned(),
            });
        }
    }
    Ok(rows)
}

fn is_rfc3339_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    let digit = |range: std::ops::Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|part| part.iter().all(u8::is_ascii_digit))
    };
    if bytes.len() < 20
        || !digit(0..4)
        || bytes.get(4) != Some(&b'-')
        || !digit(5..7)
        || bytes.get(7) != Some(&b'-')
        || !digit(8..10)
        || bytes.get(10) != Some(&b'T')
        || !digit(11..13)
        || bytes.get(13) != Some(&b':')
        || !digit(14..16)
        || bytes.get(16) != Some(&b':')
        || !digit(17..19)
    {
        return false;
    }
    let zone_start = bytes[19..]
        .iter()
        .position(|byte| matches!(byte, b'Z' | b'+' | b'-'))
        .map(|index| index + 19);
    let Some(zone_start) = zone_start else {
        return false;
    };
    if zone_start > 19 && (bytes[19] != b'.' || !digit(20..zone_start)) {
        return false;
    }
    match bytes.get(zone_start) {
        Some(b'Z') => zone_start + 1 == bytes.len(),
        Some(b'+' | b'-') => {
            bytes.len() == zone_start + 6
                && digit(zone_start + 1..zone_start + 3)
                && bytes.get(zone_start + 3) == Some(&b':')
                && digit(zone_start + 4..zone_start + 6)
        }
        _ => false,
    }
}

/// Decodes the workbook's vintage table without retaining the workbook bytes.
///
/// # Errors
///
/// Returns an error if the workbook or its expected sheet structure is invalid.
pub fn decode_gdp_vintage_history(bytes: &[u8]) -> Result<Vec<VintageObservation>> {
    let mut workbook: Xlsx<Cursor<&[u8]>> = open_workbook_from_rs(Cursor::new(bytes))
        .map_err(|_| Error::Response("GDP vintage workbook is invalid"))?;
    let range = workbook
        .worksheet_range("Vintage History")
        .map_err(|_| Error::Response("GDP vintage sheet is missing"))?;
    let mut quarter = String::new();
    let mut output = Vec::new();
    for row in range.rows() {
        let cell = |index: usize| row.get(index).map_or_else(String::new, cell_text);
        let quarter_cell = cell(0);
        if is_quarter(&quarter_cell) {
            quarter = quarter_cell;
            continue;
        }
        let vintage = cell(1);
        if vintage.is_empty() || quarter.is_empty() || vintage == "Vintage" {
            continue;
        }
        let release_date = release_date(&cell(6));
        for (column, statistic, unit) in [
            (2, "gdp", "Billions of Current Dollars"),
            (3, "gdi", "Billions of Current Dollars"),
            (4, "real_gdp_growth", "Percent Change from Preceding Period"),
            (5, "real_gdi_growth", "Percent Change from Preceding Period"),
        ] {
            let text = cell(column).replace(',', "");
            if text.is_empty() || text == "....." || text == "—" {
                continue;
            }
            let Ok(value) = text.parse::<f64>() else {
                continue;
            };
            output.push(VintageObservation {
                quarter: quarter.clone(),
                vintage: vintage.clone(),
                statistic: statistic.into(),
                value,
                unit: unit.into(),
                release_date: release_date.clone(),
                source_url: GDP_VINTAGE_URL.into(),
            });
        }
    }
    if output.is_empty() {
        return Err(Error::Response("GDP vintage sheet has no observations"));
    }
    Ok(output)
}

/// Computes a later estimate minus its initial estimate in the statistic's source units.
///
/// GDP's initial vintage is `Advance`; GDI's is `Second`, matching BEA's workbook notes.
///
/// # Errors
///
/// Returns [`Error::Unavailable`] if either estimate is absent from the workbook.
pub fn revision_from_initial(
    rows: &[VintageObservation],
    quarter: &str,
    statistic: &str,
    later_vintage: &str,
) -> Result<f64> {
    let initial_vintage = if statistic == "gdi" || statistic == "real_gdi_growth" {
        "Second"
    } else {
        "Advance"
    };
    let find = |vintage: &str| {
        rows.iter().find(|row| {
            row.quarter == quarter && row.statistic == statistic && row.vintage == vintage
        })
    };
    let initial = find(initial_vintage).ok_or(Error::Unavailable("initial estimate absent"))?;
    let later = find(later_vintage).ok_or(Error::Unavailable("later estimate absent"))?;
    if initial.unit != later.unit {
        return Err(Error::Unavailable("estimate units do not match"));
    }
    Ok(later.value - initial.value)
}

fn cell_text(cell: &Data) -> String {
    match cell {
        Data::String(value) => value.trim().to_owned(),
        Data::Float(value) => value.to_string(),
        Data::Int(value) => value.to_string(),
        _ => String::new(),
    }
}

fn is_quarter(value: &str) -> bool {
    value.len() == 6
        && value[..4].bytes().all(|byte| byte.is_ascii_digit())
        && value.as_bytes()[4] == b'Q'
        && matches!(value.as_bytes()[5], b'1'..=b'4')
}

fn release_date(value: &str) -> Option<String> {
    let date = value.split(" GDP ").next()?.split(" GDI ").next()?.trim();
    let mut parts = date.split_whitespace();
    let month = match parts.next()? {
        "Jan" => "01",
        "Feb" => "02",
        "Mar" => "03",
        "Apr" => "04",
        "May" => "05",
        "Jun" => "06",
        "Jul" => "07",
        "Aug" => "08",
        "Sep" => "09",
        "Oct" => "10",
        "Nov" => "11",
        "Dec" => "12",
        _ => return None,
    };
    let day = parts.next()?.trim_end_matches(',').parse::<u8>().ok()?;
    let year = parts.next()?.parse::<u16>().ok()?;
    (day <= 31).then(|| format!("{year:04}-{month}-{day:02}"))
}

/// Decodes a BEA Regional response and selects the latest matching line.
///
/// # Errors
///
/// Returns an error if the bytes are invalid JSON or contain no matching numeric row.
pub fn decode_observation(bytes: &[u8], line_code: &str) -> Result<(f64, String)> {
    decode_observation_for_geo(bytes, line_code, "")
}

/// Decodes a BEA Regional response and selects the latest matching line and
/// `GeoFips`. Selection is deliberately code-based; `GeoName` is display text
/// and is not a stable join key.
///
/// # Errors
///
/// Returns an error if the bytes are invalid JSON, contain a BEA error, or
/// contain no matching numeric row.
pub fn decode_observation_for_geo(
    bytes: &[u8],
    line_code: &str,
    target_geo_fips: &str,
) -> Result<(f64, String)> {
    let target = (!target_geo_fips.is_empty()).then(|| vec![target_geo_fips.to_owned()]);
    decode_observations_for_geos(bytes, line_code, target.as_deref()).and_then(|mut rows| {
        rows.pop()
            .map(|(_, value, year)| (value, year))
            .ok_or(Error::Response("BEA returned no matching observations"))
    })
}

fn decode_observations_for_geos(
    bytes: &[u8],
    line_code: &str,
    target_geo_fips: Option<&[String]>,
) -> Result<Vec<(String, f64, String)>> {
    let response: Value = serde_json::from_slice(bytes)?;
    if let Some(error) = api_error(&response) {
        return Err(Error::ApiResponse(error));
    }
    let rows = response["BEAAPI"]["Results"]["Data"]
        .as_array()
        .ok_or(Error::Response("BEA response has no data"))?;
    let mut latest: BTreeMap<String, &Value> = BTreeMap::new();
    for row in rows.iter().filter(|row| {
        row_matches_line(row, line_code)
            && target_geo_fips
                .is_none_or(|targets| targets.iter().any(|target| row_matches_geo(row, target)))
    }) {
        let geo_fips = row["GeoFips"]
            .as_str()
            .map_or_else(String::new, |v| v.trim().trim_matches('"').to_owned());
        let replace = latest.get(&geo_fips).is_none_or(|current| {
            row["TimePeriod"]
                .as_str()
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or_default()
                >= current["TimePeriod"]
                    .as_str()
                    .and_then(|v| v.parse::<u16>().ok())
                    .unwrap_or_default()
        });
        if replace {
            latest.insert(geo_fips, row);
        }
    }
    if latest.is_empty() {
        return Err(Error::Response("BEA returned no matching observations"));
    }
    latest
        .into_iter()
        .map(|(geo_fips, row)| {
            let data_value = row["DataValue"]
                .as_str()
                .ok_or(Error::Response("BEA response has no value"))?;
            let value = match data_value.trim() {
                "(D)" => return Err(Error::Unavailable("(D) disclosure suppressed")),
                "(NA)" => return Err(Error::Unavailable("(NA) not available")),
                value => value
                    .replace(',', "")
                    .parse::<f64>()
                    .map_err(|_| Error::Response("BEA value is not numeric"))?,
            };
            let year = row["TimePeriod"]
                .as_str()
                .ok_or(Error::Response("BEA response has no period"))?
                .to_owned();
            Ok((geo_fips, value, year))
        })
        .collect()
}

/// One geography's latest row: `(GeoFips, value, year)`.
pub type AllObservation = (String, Option<f64>, String);

/// Every geography's latest row of `line_code` in a Regional API response:
/// `(GeoFips, value, year)`, the value `None` for `(D)`, `(NA)` or any other
/// non-numeric cell.
///
/// # Errors
///
/// Returns an error for an API error document or a response with no data.
pub fn decode_all_observations(bytes: &[u8], line_code: &str) -> Result<Vec<AllObservation>> {
    let response: Value = serde_json::from_slice(bytes)?;
    if let Some(error) = api_error(&response) {
        return Err(Error::ApiResponse(error));
    }
    let rows = response["BEAAPI"]["Results"]["Data"]
        .as_array()
        .ok_or(Error::Response("BEA response has no data"))?;
    let period = |row: &Value| {
        row["TimePeriod"]
            .as_str()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or_default()
    };
    let mut latest: BTreeMap<String, &Value> = BTreeMap::new();
    for row in rows.iter().filter(|row| row_matches_line(row, line_code)) {
        let geo_fips = row["GeoFips"]
            .as_str()
            .map_or_else(String::new, |v| v.trim().trim_matches('"').to_owned());
        if latest
            .get(&geo_fips)
            .is_none_or(|current| period(row) >= period(current))
        {
            latest.insert(geo_fips, row);
        }
    }
    Ok(latest
        .into_iter()
        .map(|(geo_fips, row)| {
            let value = row["DataValue"]
                .as_str()
                .and_then(|value| value.trim().replace(',', "").parse::<f64>().ok());
            let year = row["TimePeriod"].as_str().unwrap_or_default().to_owned();
            (geo_fips, value, year)
        })
        .collect())
}

fn api_error(response: &Value) -> Option<String> {
    let error = response.pointer("/BEAAPI/Results/Error")?;
    (!error.is_null()).then(|| {
        serde_json::to_string(error).unwrap_or_else(|_| "{\"unserializable\":true}".to_owned())
    })
}

fn decode_parameter_values(response: &Value) -> Result<Vec<String>> {
    response["BEAAPI"]["Results"]["ParamValue"]
        .as_array()
        .ok_or(Error::Response("BEA parameter response has no values"))
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value["Key"].as_str().map(str::to_owned))
                .collect()
        })
}

/// The live API labels a row `Code: "<TABLE>-<line>"`; older payloads carry `LineCode`.
fn row_matches_line(row: &Value, line_code: &str) -> bool {
    row["LineCode"].as_str() == Some(line_code)
        || row["Code"]
            .as_str()
            .and_then(|code| code.rsplit_once('-'))
            .is_some_and(|(_, line)| line == line_code)
}

fn row_matches_geo(row: &Value, target_geo_fips: &str) -> bool {
    row["GeoFips"]
        .as_str()
        .is_some_and(|geo_fips| geo_fips.trim().trim_matches('"') == target_geo_fips)
}

fn safe_url(url: &reqwest::Url) -> String {
    let mut clean = url.clone();
    clean.query_pairs_mut().clear();
    for (key, value) in url.query_pairs() {
        if !key.eq_ignore_ascii_case("userid") {
            clean.query_pairs_mut().append_pair(&key, &value);
        }
    }
    clean.to_string()
}

fn retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn retry_delay(attempt: u32) -> Duration {
    let ceiling_ms = RETRY_BASE_MS
        .saturating_mul(1_u64 << attempt.min(7))
        .min(RETRY_MAX_MS);
    Duration::from_millis(fastrand::u64(0..=ceiling_ms))
}

/// The cached response at `path` when it is younger than [`CACHE_MAX_AGE`] at `now`.
fn read_fresh(path: &std::path::Path, now: std::time::SystemTime) -> Result<Option<Vec<u8>>> {
    let written = match std::fs::metadata(path) {
        Ok(metadata) => metadata.modified()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // A file dated after `now` (clock skew) counts as just written.
    if now.duration_since(written).unwrap_or_default() >= CACHE_MAX_AGE {
        return Ok(None);
    }
    Ok(Some(std::fs::read(path)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cached_response_expires_after_a_day() {
        let path = std::env::temp_dir().join(format!("bea-cache-age-{}.json", std::process::id()));
        std::fs::write(&path, b"{}").expect("write the cached response");
        let written = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .expect("its age");
        let at = |age| read_fresh(&path, written + age).expect("read the cache");
        assert_eq!(at(Duration::from_hours(23)).as_deref(), Some(&b"{}"[..]));
        assert_eq!(at(CACHE_MAX_AGE), None);
        std::fs::remove_file(&path).expect("remove the cached response");
        assert_eq!(at(Duration::ZERO), None);
    }

    #[test]
    fn decodes_release_schedule_entries_and_preserves_duplicates() {
        let bytes = br#"{"file_last_updated":"2026-12-10T11:53:17.821027","Gross Domestic Product":{"release_dates":["2026-12-23T13:30:00+00:00"]},"Trade":{"release_dates":["2026-12-23T13:30:00+00:00","2027-01-07T13:30:00+00:00"]}}"#;
        let rows = decode_release_schedule(bytes).expect("release schedule decodes");
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|row| {
            row.release == "Gross Domestic Product"
                && row.release_date == "2026-12-23T13:30:00+00:00"
        }));
        assert_eq!(
            rows.iter()
                .filter(|row| row.release == "Trade" && row.release_date.starts_with("2026"))
                .count(),
            1
        );
    }

    #[test]
    fn validates_rfc3339_release_timestamps() {
        for timestamp in ["2026-12-23T13:30:00+00:00", "2026-12-23T13:30:00.123Z"] {
            assert!(is_rfc3339_timestamp(timestamp), "{timestamp}");
        }
        assert!(!is_rfc3339_timestamp("2026-12-23T13:30:00"));
        assert!(!is_rfc3339_timestamp("2026-12-23T13:30:00+0x:00"));
    }

    #[test]
    fn rejects_release_schedule_without_timestamp_rows() {
        let bytes = br#"{"Gross Domestic Product":{"release_dates":["not-a-date"]}}"#;
        assert!(matches!(
            decode_release_schedule(bytes),
            Err(Error::Response("release date must be an RFC3339 timestamp"))
        ));
    }

    #[test]
    fn decodes_live_code_labelled_rows() {
        let bytes = br#"{"BEAAPI":{"Results":{"Data":[{"Code":"CAINC1-3","DataValue":"64380","TimePeriod":"2020"},{"Code":"CAINC1-3","DataValue":"70150","TimePeriod":"2021"},{"Code":"CAINC1-2","DataValue":"9","TimePeriod":"2022"}]}}}"#;
        assert_eq!(
            decode_observation(bytes, "3").expect("live shape decodes"),
            (70150.0, "2021".to_owned())
        );
    }

    #[test]
    fn metro_responses_join_on_geofips_not_geoname() {
        let bytes = br#"{"BEAAPI":{"Results":{"Data":[
            {"GeoFips":"35620","GeoName":"New York-Newark-Jersey City, NY-NJ","Code":"CAGDP2-1","DataValue":"100","TimePeriod":"2023"},
            {"GeoFips":"31080","GeoName":"Los Angeles-Long Beach-Anaheim, CA","Code":"CAGDP2-1","DataValue":"200","TimePeriod":"2024"},
            {"GeoFips":"35620","GeoName":"Renamed metro label","Code":"CAGDP2-1","DataValue":"300","TimePeriod":"2024"}
        ]}}}"#;
        assert_eq!(
            decode_observation_for_geo(bytes, "1", "35620").expect("metro row decodes"),
            (300.0, "2024".to_owned())
        );
    }

    #[test]
    fn preserves_the_exact_structured_bea_error_without_the_request_key() {
        let bytes = br#"{"BEAAPI":{"Results":{"Error":{"APIErrorCode":"101","APIErrorDescription":"Invalid Request - no MSA data for this table"}}}}"#;
        let error = decode_observation_for_geo(bytes, "1", "35620")
            .expect_err("the structured BEA error must be returned");
        assert_eq!(
            error.to_string(),
            r#"BEA API error response: {"APIErrorCode":"101","APIErrorDescription":"Invalid Request - no MSA data for this table"}"#
        );
        assert!(!error.to_string().contains("UserID"));
    }

    #[test]
    fn parses_filtered_geography_metadata_keys() {
        let response = serde_json::json!({
            "BEAAPI": {"Results": {"ParamValue": [
                {"Key": "00000", "Desc": "United States"},
                {"Key": "35620", "Desc": "New York metro"}
            ]}}
        });
        assert_eq!(
            decode_parameter_values(&response).expect("metadata values"),
            ["00000", "35620"]
        );
    }

    #[test]
    fn decodes_latest_matching_synthetic_fixture() {
        let bytes = include_bytes!("../tests/fixtures/regional-response.json");
        assert_eq!(
            decode_observation(bytes, "3").expect("fixture decodes"),
            (83_417.0, "2097".to_owned())
        );
    }

    #[test]
    fn decodes_every_geography_with_suppressed_cells_as_none() {
        let bytes = br#"{"BEAAPI":{"Results":{"Data":[
            {"GeoFips":"26163","LineCode":"1","DataValue":"90,000","TimePeriod":"2023"},
            {"GeoFips":"26163","LineCode":"1","DataValue":"95,000","TimePeriod":"2024"},
            {"GeoFips":"26161","LineCode":"1","DataValue":"(D)","TimePeriod":"2024"},
            {"GeoFips":"26161","LineCode":"2","DataValue":"7","TimePeriod":"2024"}]}}}"#;
        assert_eq!(
            decode_all_observations(bytes, "1").expect("fixture decodes"),
            [
                ("26161".to_owned(), None, "2024".to_owned()),
                ("26163".to_owned(), Some(95_000.0), "2024".to_owned()),
            ]
        );
    }

    #[test]
    fn reports_disclosure_and_unavailable_cells_without_zero() {
        for marker in ["(D)", "(NA)"] {
            let bytes = format!(
                "{{\"BEAAPI\":{{\"Results\":{{\"Data\":[{{\"LineCode\":\"60\",\"DataValue\":\"{marker}\",\"TimePeriod\":\"2024\"}}]}}}}}}"
            );
            let error = decode_observation(bytes.as_bytes(), "60")
                .expect_err("BEA markers must not become numeric values");
            assert!(matches!(error, Error::Unavailable(_)));
        }
    }

    #[test]
    fn credential_is_removed_from_source_url() {
        let url =
            reqwest::Url::parse("https://apps.bea.gov/api/data/?UserID=secret&method=GetData")
                .expect("URL parses");
        let safe = safe_url(&url);
        assert!(!safe.contains("secret"));
        assert!(safe.contains("method=GetData"));
    }

    #[test]
    fn retries_server_errors_with_jittered_backoff() {
        for status in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::GATEWAY_TIMEOUT,
        ] {
            assert!(retryable(status), "{status} must be retried");
        }
        assert!(retryable(StatusCode::TOO_MANY_REQUESTS));
        assert!(!retryable(StatusCode::BAD_REQUEST));
        for attempt in 0..MAX_ATTEMPTS {
            let ceiling = (RETRY_BASE_MS * (1_u64 << attempt.min(7))).min(RETRY_MAX_MS);
            assert!(retry_delay(attempt) <= Duration::from_millis(ceiling));
        }
        assert!(retry_delay(4) <= Duration::from_secs(10));
    }

    #[test]
    fn retries_a_503_before_accepting_success() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("test server binds");
        let address = listener.local_addr().expect("test server address");
        let server = thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().expect("test request arrives");
                let mut request = [0_u8; 1024];
                let _bytes_read = stream.read(&mut request).expect("test request reads");
                let response = if attempt == 0 {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 109\r\nConnection: close\r\n\r\n{\"BEAAPI\":{\"Results\":{\"Data\":[{\"GeoFips\":\"36061\",\"Code\":\"CAGDP2-12\",\"DataValue\":\"42\",\"TimePeriod\":\"2024\"}]}}}"
                };
                stream
                    .write_all(response.as_bytes())
                    .expect("test response writes");
            }
        });
        let client = Client::new("test-key")
            .expect("client builds")
            .with_api_url(format!("http://{address}/api/data/"));
        let observation = client
            .get_data("CAGDP2", "12", "36061", "LAST5")
            .expect("503 is retried");
        assert_eq!(observation.value, 42.0);
        server.join().expect("test server exits");
    }

    #[test]
    fn retries_four_server_errors_before_success_without_short_backoff_cap() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("test server binds");
        let address = listener.local_addr().expect("test server address");
        let server = thread::spawn(move || {
            for attempt in 0..5 {
                let (mut stream, _) = listener.accept().expect("test request arrives");
                let mut request = [0_u8; 1024];
                let _bytes_read = stream.read(&mut request).expect("test request reads");
                let response = if attempt < 4 {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                };
                stream
                    .write_all(response.as_bytes())
                    .expect("test response writes");
            }
        });
        let client = Client::new("test-key").expect("client builds");
        let url = reqwest::Url::parse(&format!("http://{address}/regional")).expect("URL parses");
        let mut delays = Vec::new();
        let bytes = client
            .download_with(&url, &mut |delay| delays.push(delay))
            .expect("four 503 responses are retried");
        assert_eq!(bytes, b"{}".to_vec());
        assert_eq!(delays.len(), 4);
        assert!(delays.iter().all(|delay| *delay <= Duration::from_secs(10)));
        server.join().expect("test server exits");
    }

    #[test]
    fn release_dates_are_only_returned_when_explicitly_parseable() {
        assert_eq!(
            release_date("Nov 25, 2026 GDP not open for revision"),
            Some("2026-11-25".into())
        );
        assert_eq!(release_date("GDI not published"), None);
        assert!(is_quarter("2026Q2"));
        assert!(!is_quarter("2026Q5"));
    }

    #[test]
    fn revision_preserves_source_units_and_uses_the_correct_initial_estimate() {
        let row = |vintage: &str, statistic: &str, value: f64| VintageObservation {
            quarter: "2026Q2".into(),
            vintage: vintage.into(),
            statistic: statistic.into(),
            value,
            unit: "Billions of Current Dollars".into(),
            release_date: None,
            source_url: GDP_VINTAGE_URL.into(),
        };
        let rows = [
            row("Advance", "gdp", 32_475.2),
            row("Third", "gdp", 32_563.0),
            row("Second", "gdi", 32_245.1),
            row("Third", "gdi", 32_752.5),
        ];
        assert!(
            (revision_from_initial(&rows, "2026Q2", "gdp", "Third").expect("GDP revision") - 87.8)
                .abs()
                < 1e-9
        );
        assert!(
            (revision_from_initial(&rows, "2026Q2", "gdi", "Third").expect("GDI revision") - 507.4)
                .abs()
                < 1e-9
        );
        assert!(revision_from_initial(&rows, "2026Q2", "gdp", "Missing").is_err());
    }

    #[test]
    fn parses_synthetic_xlsx_rows_and_skips_missing_gdi_cells() {
        let rows =
            decode_gdp_vintage_history(include_bytes!("../tests/fixtures/gdp-vintage-mini.xlsx"))
                .expect("synthetic workbook decodes");
        assert!(rows.iter().any(|row| {
            row.quarter == "2026Q2"
                && row.vintage == "Advance"
                && row.statistic == "gdp"
                && (row.value - 32_475.2).abs() < 1e-9
                && row.unit == "Billions of Current Dollars"
                && row.release_date.as_deref() == Some("2026-07-30")
        }));
        assert!(!rows
            .iter()
            .any(|row| row.vintage == "Advance" && row.statistic == "gdi"));
        assert!(
            (revision_from_initial(&rows, "2026Q2", "gdp", "Third").expect("GDP revision") - 87.8)
                .abs()
                < 1e-9
        );
    }

    #[test]
    #[ignore = "live BEA keyless GDP/GDI archive check"]
    fn live_gdp_vintage_history_contains_multiple_quarters_and_releases() {
        let rows = Client::keyless()
            .expect("keyless client builds")
            .get_gdp_vintage_history()
            .expect("live BEA workbook parses");
        assert!(rows
            .iter()
            .any(|row| row.statistic == "gdp" && row.vintage == "Advance"));
        assert!(rows
            .iter()
            .any(|row| row.statistic == "gdi" && row.release_date.is_some()));
        assert!(rows.iter().any(|row| row.quarter != "2026Q3"));
        assert!(rows
            .iter()
            .any(|row| row.quarter == "2026Q2" && row.vintage == "Third"));
        assert!(rows.iter().all(|row| row.source_url == GDP_VINTAGE_URL));
        for row in rows.iter().filter(|row| row.quarter == "2026Q2") {
            println!(
                "LIVE {} {} {} {} {:?}",
                row.quarter, row.vintage, row.statistic, row.value, row.release_date
            );
        }
        println!(
            "LIVE GDP 2026Q2 third minus advance: {} billions of current dollars",
            revision_from_initial(&rows, "2026Q2", "gdp", "Third").expect("GDP revision exists")
        );
        println!(
            "LIVE GDI 2026Q2 third minus second: {} billions of current dollars",
            revision_from_initial(&rows, "2026Q2", "gdi", "Third").expect("GDI revision exists")
        );
    }

    #[test]
    #[ignore = "live BEA API check; requires BEA_API_KEY and network access"]
    fn live_regional_api_request() {
        // The key comes from the environment.
        let Ok(key) = std::env::var(API_KEY_ENV) else {
            eprintln!("credential_missing: {API_KEY_ENV}");
            return;
        };
        let client = Client::new(key).expect("client builds");
        let observation = client
            .get_data("CAINC1", "3", "00000", "LAST5")
            .expect("live BEA request");
        assert!(observation.value.is_finite());
    }
}
