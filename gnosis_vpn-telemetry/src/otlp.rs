//! Prometheus families to an OTLP/HTTP protobuf metrics export.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
use opentelemetry_proto::tonic::metrics::v1::{
    AggregationTemporality, Gauge, Histogram, HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics,
    ScopeMetrics, Sum, Summary, SummaryDataPoint, metric, number_data_point, summary_data_point,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message as _;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use thiserror::Error;
use url::Url;

use crate::prometheus::{Family, Kind, Series, Value};

const SCOPE_NAME: &str = env!("CARGO_PKG_NAME");

/// Resource attributes and the start of the cumulative series; fixed for the process's life.
#[derive(Clone, Debug)]
pub struct Context {
    pub resource: BTreeMap<String, String>,
    pub start: SystemTime,
}

fn nanos(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

fn attributes(map: &BTreeMap<String, String>) -> Vec<KeyValue> {
    map.iter()
        .map(|(key, value)| KeyValue {
            key: key.clone(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.clone())),
            }),
            ..Default::default()
        })
        .collect()
}

/// One request holding every family, observed at `now`.
pub fn request(ctx: &Context, families: &[Family], now: SystemTime) -> ExportMetricsServiceRequest {
    let metrics = families.iter().map(|f| metric(ctx, f, now)).collect();
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: attributes(&ctx.resource),
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                scope: Some(InstrumentationScope {
                    name: SCOPE_NAME.into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    ..Default::default()
                }),
                metrics,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

fn metric(ctx: &Context, family: &Family, now: SystemTime) -> Metric {
    let (start, time) = (nanos(ctx.start), nanos(now));
    let cumulative = AggregationTemporality::Cumulative as i32;
    let data = match family.kind {
        Kind::Gauge => metric::Data::Gauge(Gauge {
            data_points: family.series.iter().filter_map(|s| number(s, start, time)).collect(),
        }),
        Kind::Counter => metric::Data::Sum(Sum {
            data_points: family.series.iter().filter_map(|s| number(s, start, time)).collect(),
            aggregation_temporality: cumulative,
            is_monotonic: true,
        }),
        Kind::Histogram => metric::Data::Histogram(Histogram {
            data_points: family.series.iter().filter_map(|s| histogram(s, start, time)).collect(),
            aggregation_temporality: cumulative,
        }),
        Kind::Summary => metric::Data::Summary(Summary {
            data_points: family.series.iter().filter_map(|s| summary(s, start, time)).collect(),
        }),
    };
    Metric {
        name: family.name.clone(),
        description: family.help.clone(),
        data: Some(data),
        ..Default::default()
    }
}

fn number(series: &Series, start: u64, time: u64) -> Option<NumberDataPoint> {
    let Value::Scalar(value) = series.value else {
        return None;
    };
    Some(NumberDataPoint {
        attributes: attributes(&series.labels),
        start_time_unix_nano: start,
        time_unix_nano: time,
        value: Some(number_data_point::Value::AsDouble(value)),
        ..Default::default()
    })
}

fn histogram(series: &Series, start: u64, time: u64) -> Option<HistogramDataPoint> {
    let Value::Histogram { buckets, sum, count } = &series.value else {
        return None;
    };
    // one count per bucket: the difference of the cumulative ones, then what is left up to +Inf
    let mut bucket_counts = Vec::with_capacity(buckets.len() + 1);
    let mut previous = 0;
    for (_, cumulative) in buckets {
        bucket_counts.push(cumulative - previous);
        previous = *cumulative;
    }
    bucket_counts.push(count - previous);
    Some(HistogramDataPoint {
        attributes: attributes(&series.labels),
        start_time_unix_nano: start,
        time_unix_nano: time,
        count: *count,
        sum: Some(*sum),
        bucket_counts,
        explicit_bounds: buckets.iter().map(|(bound, _)| *bound).collect(),
        ..Default::default()
    })
}

fn summary(series: &Series, start: u64, time: u64) -> Option<SummaryDataPoint> {
    let Value::Summary { quantiles, sum, count } = &series.value else {
        return None;
    };
    Some(SummaryDataPoint {
        attributes: attributes(&series.labels),
        start_time_unix_nano: start,
        time_unix_nano: time,
        count: *count,
        sum: *sum,
        quantile_values: quantiles
            .iter()
            .map(|(quantile, value)| summary_data_point::ValueAtQuantile {
                quantile: *quantile,
                value: *value,
            })
            .collect(),
        ..Default::default()
    })
}

#[derive(Debug, Error)]
pub enum PushError {
    #[error("the request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("the collector answered {status}: {body}")]
    Status { status: reqwest::StatusCode, body: String },
}

#[derive(Debug, Error)]
pub enum HeaderError {
    #[error("header name {0:?} is not valid")]
    Name(String),
    #[error("value of header {0:?} is not valid")]
    Value(String),
}

/// Pushes requests to one collector.
#[derive(Clone, Debug)]
pub struct Exporter {
    client: reqwest::Client,
    url: Url,
    headers: HeaderMap,
}

impl Exporter {
    pub fn new(url: Url, headers: &BTreeMap<String, String>, timeout: Duration) -> Result<Self, crate::error::Error> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            let header_name =
                HeaderName::from_bytes(name.as_bytes()).map_err(|_| crate::error::Error::InvalidArgument {
                    what: "header",
                    reason: HeaderError::Name(name.clone()).to_string(),
                })?;
            let mut header_value = HeaderValue::from_str(value).map_err(|_| crate::error::Error::InvalidArgument {
                what: "header",
                reason: HeaderError::Value(name.clone()).to_string(),
            })?;
            // keeps credentials out of debug output
            header_value.set_sensitive(true);
            map.insert(header_name, header_value);
        }
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")))
            // a redirect would carry the metrics, and any credential header, to another origin
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            url,
            headers: map,
        })
    }

    pub async fn push(&self, request: &ExportMetricsServiceRequest) -> Result<(), PushError> {
        let response = self
            .client
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/x-protobuf")
            .body(request.encode_to_vec())
            .send()
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let body = response.text().await.unwrap_or_default();
        Err(PushError::Status {
            status,
            body: body.chars().take(200).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prometheus::parse;

    fn ctx() -> Context {
        Context {
            resource: BTreeMap::from([("service.name".to_owned(), "svc".to_owned())]),
            start: UNIX_EPOCH + Duration::from_secs(10),
        }
    }

    fn built(text: &str) -> Vec<Metric> {
        let req = request(&ctx(), &parse(text), UNIX_EPOCH + Duration::from_secs(20));
        req.resource_metrics[0].scope_metrics[0].metrics.clone()
    }

    #[test]
    fn resource_and_scope_are_set() {
        let req = request(&ctx(), &[], UNIX_EPOCH);
        let rm = &req.resource_metrics[0];
        assert_eq!(rm.resource.as_ref().unwrap().attributes[0].key, "service.name");
        assert_eq!(rm.scope_metrics[0].scope.as_ref().unwrap().name, SCOPE_NAME);
    }

    #[test]
    fn counters_are_cumulative_monotonic_sums() {
        let metrics = built("# HELP c things\n# TYPE c counter\nc{a=\"b\"} 3\n");
        assert_eq!(metrics[0].name, "c");
        assert_eq!(metrics[0].description, "things");
        let Some(metric::Data::Sum(sum)) = &metrics[0].data else {
            panic!("sum")
        };
        assert!(sum.is_monotonic);
        assert_eq!(sum.aggregation_temporality, AggregationTemporality::Cumulative as i32);
        let point = &sum.data_points[0];
        assert_eq!(point.value, Some(number_data_point::Value::AsDouble(3.0)));
        assert_eq!(point.attributes[0].key, "a");
        assert_eq!(point.start_time_unix_nano, 10_000_000_000);
        assert_eq!(point.time_unix_nano, 20_000_000_000);
    }

    #[test]
    fn gauges_are_gauges() {
        let metrics = built("# TYPE g gauge\ng 1.5\n");
        let Some(metric::Data::Gauge(gauge)) = &metrics[0].data else {
            panic!("gauge")
        };
        assert_eq!(
            gauge.data_points[0].value,
            Some(number_data_point::Value::AsDouble(1.5))
        );
    }

    #[test]
    fn histogram_buckets_become_per_bucket_counts() {
        let metrics = built(
            "# TYPE h histogram\nh_bucket{le=\"0.5\"} 1\nh_bucket{le=\"1\"} 3\nh_bucket{le=\"+Inf\"} 4\nh_sum 2.5\nh_count 4\n",
        );
        let Some(metric::Data::Histogram(h)) = &metrics[0].data else {
            panic!("histogram")
        };
        let point = &h.data_points[0];
        assert_eq!(point.explicit_bounds, vec![0.5, 1.0]);
        assert_eq!(point.bucket_counts, vec![1, 2, 1]);
        assert_eq!(point.count, 4);
        assert_eq!(point.sum, Some(2.5));
    }

    #[test]
    fn summaries_keep_their_quantiles() {
        let metrics = built("# TYPE s summary\ns{quantile=\"0.5\"} 5\ns_sum 10\ns_count 2\n");
        let Some(metric::Data::Summary(s)) = &metrics[0].data else {
            panic!("summary")
        };
        assert_eq!(s.data_points[0].quantile_values[0].quantile, 0.5);
        assert_eq!(s.data_points[0].count, 2);
    }

    #[test]
    fn the_request_survives_the_wire() {
        let req = request(
            &ctx(),
            &parse("# TYPE g gauge\ng 1\n"),
            UNIX_EPOCH + Duration::from_secs(1),
        );
        let decoded = ExportMetricsServiceRequest::decode(req.encode_to_vec().as_slice()).expect("decodes");
        assert_eq!(decoded, req);
    }

    #[test]
    fn bad_headers_are_rejected_up_front() {
        let url: Url = "http://c/v1/metrics".parse().unwrap();
        let bad_name = BTreeMap::from([("bad name".to_owned(), "v".to_owned())]);
        assert!(Exporter::new(url.clone(), &bad_name, Duration::from_secs(1)).is_err());
        let bad_value = BTreeMap::from([("ok".to_owned(), "line\nbreak".to_owned())]);
        assert!(Exporter::new(url, &bad_value, Duration::from_secs(1)).is_err());
    }
}
