//! Parser for the Prometheus text exposition `gnosis_vpn-ctl telemetry` prints.
//!
//! Samples are grouped into metric families by their declared `# TYPE`; undeclared ones are gauges.
//! A histogram or summary is assembled from its `_bucket`/`_sum`/`_count`/quantile lines.

use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Counter,
    Gauge,
    Histogram,
    Summary,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Family {
    pub name: String,
    pub help: String,
    pub kind: Kind,
    pub series: Vec<Series>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Series {
    pub labels: BTreeMap<String, String>,
    pub value: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Scalar(f64),
    Histogram {
        /// Cumulative counts at the finite upper bounds, ascending; the `+Inf` bucket is `count`.
        buckets: Vec<(f64, u64)>,
        sum: f64,
        count: u64,
    },
    Summary {
        quantiles: Vec<(f64, f64)>,
        sum: f64,
        count: u64,
    },
}

struct Raw {
    name: String,
    labels: BTreeMap<String, String>,
    value: f64,
}

enum Role {
    Scalar(Kind),
    Bucket(String),
    Sum(String),
    Count(String),
    Quantile(String),
    Skip,
}

/// Partial histogram or summary, until its lines are all seen.
#[derive(Default)]
struct Parts {
    buckets: Vec<(f64, f64)>,
    quantiles: Vec<(f64, f64)>,
    sum: Option<f64>,
    count: Option<f64>,
}

/// The families in `text`, in order of first appearance. Lines that do not parse are skipped.
pub fn parse(text: &str) -> Vec<Family> {
    let mut types: HashMap<&str, &str> = HashMap::new();
    let mut helps: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            if let Some((name, ty)) = rest.split_once(' ') {
                types.insert(name, ty.trim());
            }
        } else if let Some((name, help)) = line.strip_prefix("# HELP ").and_then(|rest| rest.split_once(' ')) {
            helps.insert(name, help);
        }
    }

    let mut builder = Builder::default();
    for raw in text.lines().filter_map(parse_line) {
        match role(&raw, &types) {
            Role::Skip => {}
            Role::Scalar(kind) => {
                if raw.value.is_finite() {
                    let help = help_for(&helps, &raw.name);
                    builder.scalar(raw, kind, help);
                }
            }
            Role::Bucket(base) => builder.part(&base, raw, &helps, &types, Part::Bucket),
            Role::Sum(base) => builder.part(&base, raw, &helps, &types, Part::Sum),
            Role::Count(base) => builder.part(&base, raw, &helps, &types, Part::Count),
            Role::Quantile(base) => builder.part(&base, raw, &helps, &types, Part::Quantile),
        }
    }
    builder.finish()
}

fn help_for(helps: &HashMap<&str, &str>, name: &str) -> String {
    let found = helps
        .get(name)
        .or_else(|| name.strip_suffix("_total").and_then(|base| helps.get(base)));
    found.map(|h| unescape_help(h)).unwrap_or_default()
}

fn role(raw: &Raw, types: &HashMap<&str, &str>) -> Role {
    let name = raw.name.as_str();
    if name.ends_with("_created") && !types.contains_key(name) {
        return Role::Skip;
    }
    if let Some(ty) = types.get(name) {
        return match *ty {
            "counter" => Role::Scalar(Kind::Counter),
            "summary" if raw.labels.contains_key("quantile") => Role::Quantile(name.to_owned()),
            // a histogram's own name carries no sample
            "histogram" | "gaugehistogram" | "summary" => Role::Skip,
            _ => Role::Scalar(Kind::Gauge),
        };
    }
    for (suffix, make) in [
        ("_bucket", Role::Bucket as fn(String) -> Role),
        ("_sum", Role::Sum),
        ("_count", Role::Count),
    ] {
        if let Some(base) = name.strip_suffix(suffix) {
            match types.get(base).copied() {
                Some("histogram" | "gaugehistogram") => return make(base.to_owned()),
                Some("summary") if suffix != "_bucket" => return make(base.to_owned()),
                _ => {}
            }
        }
    }
    // OpenMetrics declares `foo` and samples `foo_total`
    let declared_counter = name
        .strip_suffix("_total")
        .is_some_and(|base| types.get(base) == Some(&"counter"));
    if declared_counter {
        return Role::Scalar(Kind::Counter);
    }
    Role::Scalar(Kind::Gauge)
}

enum Part {
    Bucket,
    Sum,
    Count,
    Quantile,
}

#[derive(Default)]
struct Builder {
    families: Vec<Family>,
    /// Family index by name.
    index: HashMap<String, usize>,
    /// Pending parts by (family index, labels without `le`/`quantile`), with the series slot they fill.
    parts: Vec<(usize, BTreeMap<String, String>, Parts)>,
}

impl Builder {
    fn family(&mut self, name: &str, kind: Kind, help: String) -> usize {
        if let Some(&i) = self.index.get(name) {
            return i;
        }
        self.families.push(Family {
            name: name.to_owned(),
            help,
            kind,
            series: Vec::new(),
        });
        self.index.insert(name.to_owned(), self.families.len() - 1);
        self.families.len() - 1
    }

    fn scalar(&mut self, raw: Raw, kind: Kind, help: String) {
        let i = self.family(&raw.name, kind, help);
        self.families[i].series.push(Series {
            labels: raw.labels,
            value: Value::Scalar(raw.value),
        });
    }

    fn part(&mut self, base: &str, mut raw: Raw, helps: &HashMap<&str, &str>, types: &HashMap<&str, &str>, part: Part) {
        let kind = if types.get(base) == Some(&"summary") {
            Kind::Summary
        } else {
            Kind::Histogram
        };
        let i = self.family(base, kind, help_for(helps, base));
        let bound = raw.labels.remove("le").and_then(|le| parse_float(&le));
        let quantile = raw.labels.remove("quantile").and_then(|q| parse_float(&q));
        let slot = match self.parts.iter().position(|(f, l, _)| *f == i && *l == raw.labels) {
            Some(slot) => slot,
            None => {
                self.parts.push((i, raw.labels.clone(), Parts::default()));
                self.parts.len() - 1
            }
        };
        let parts = &mut self.parts[slot].2;
        match part {
            Part::Bucket => {
                if let Some(bound) = bound {
                    parts.buckets.push((bound, raw.value));
                }
            }
            Part::Quantile => match quantile {
                Some(q) if raw.value.is_finite() => parts.quantiles.push((q, raw.value)),
                _ => {}
            },
            Part::Sum => parts.sum = Some(raw.value),
            Part::Count => parts.count = Some(raw.value),
        }
    }

    fn finish(mut self) -> Vec<Family> {
        for (i, labels, parts) in std::mem::take(&mut self.parts) {
            let value = match self.families[i].kind {
                Kind::Summary => summary(parts),
                _ => histogram(parts),
            };
            if let Some(value) = value {
                self.families[i].series.push(Series { labels, value });
            }
        }
        self.families.retain(|f| !f.series.is_empty());
        self.families
    }
}

fn whole(v: f64) -> Option<u64> {
    (v.is_finite() && v >= 0.0 && v < u64::MAX as f64).then_some(v.round() as u64)
}

fn histogram(mut parts: Parts) -> Option<Value> {
    parts.buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    let inf = parts.buckets.iter().find(|(b, _)| b.is_infinite()).map(|(_, c)| *c);
    let count = whole(parts.count.or(inf)?)?;
    let sum = parts.sum.filter(|s| s.is_finite()).unwrap_or(0.0);
    let mut buckets = Vec::new();
    let mut previous = 0;
    for (bound, cumulative) in parts.buckets.iter().filter(|(b, _)| b.is_finite()) {
        let cumulative = whole(*cumulative)?;
        // cumulative counts never fall; a series that does is garbage
        if cumulative < previous || cumulative > count {
            return None;
        }
        previous = cumulative;
        buckets.push((*bound, cumulative));
    }
    Some(Value::Histogram { buckets, sum, count })
}

fn summary(mut parts: Parts) -> Option<Value> {
    parts.quantiles.sort_by(|a, b| a.0.total_cmp(&b.0));
    let count = whole(parts.count?)?;
    let sum = parts.sum.filter(|s| s.is_finite()).unwrap_or(0.0);
    Some(Value::Summary {
        quantiles: parts.quantiles,
        sum,
        count,
    })
}

fn parse_float(text: &str) -> Option<f64> {
    match text {
        "+Inf" | "Inf" => Some(f64::INFINITY),
        "-Inf" => Some(f64::NEG_INFINITY),
        other => other.parse().ok(),
    }
}

fn unescape_help(help: &str) -> String {
    help.replace("\\n", "\n").replace("\\\\", "\\")
}

/// `name{a="1",b="2"} 3.5 [timestamp]`, or `name 3.5`; comments and blanks give none.
fn parse_line(line: &str) -> Option<Raw> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let name_end = line.find(['{', ' ', '\t'])?;
    let (name, rest) = line.split_at(name_end);
    let (labels, rest) = match rest.strip_prefix('{') {
        Some(labels) => parse_labels(labels)?,
        None => (BTreeMap::new(), rest),
    };
    let value = parse_float(rest.split_whitespace().next()?)?;
    Some(Raw {
        name: name.to_owned(),
        labels,
        value,
    })
}

/// The labels after `{` up to the closing `}`, and what follows it.
fn parse_labels(mut s: &str) -> Option<(BTreeMap<String, String>, &str)> {
    let mut labels = BTreeMap::new();
    loop {
        s = s.trim_start_matches([' ', ',']);
        if let Some(rest) = s.strip_prefix('}') {
            return Some((labels, rest));
        }
        let (key, rest) = s.split_once('=')?;
        let rest = rest.strip_prefix('"')?;
        let mut value = String::new();
        let mut chars = rest.char_indices();
        let end = loop {
            let (i, c) = chars.next()?;
            match c {
                '"' => break i,
                '\\' => match chars.next()?.1 {
                    'n' => value.push('\n'),
                    other => value.push(other),
                },
                c => value.push(c),
            }
        };
        labels.insert(key.trim().to_owned(), value);
        s = &rest[end + 1..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(families: &'a [Family], name: &str) -> &'a Family {
        families
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("no family {name}"))
    }

    #[test]
    fn gauges_keep_labels_help_and_escapes() {
        let families = parse(
            "# HELP surb Estimated buffer\n# TYPE surb gauge\nsurb{session_id=\"aa\"} 12\nsurb{session_id=\"d\\\"d\",k=\"x\"} 7.5\n",
        );
        let f = find(&families, "surb");
        assert_eq!(f.kind, Kind::Gauge);
        assert_eq!(f.help, "Estimated buffer");
        assert_eq!(f.series.len(), 2);
        assert_eq!(f.series[0].labels["session_id"], "aa");
        assert_eq!(f.series[0].value, Value::Scalar(12.0));
        assert_eq!(f.series[1].labels["session_id"], "d\"d");
        assert_eq!(f.series[1].labels["k"], "x");
    }

    #[test]
    fn counters_by_type_and_openmetrics_total() {
        let families = parse("# TYPE deposits counter\ndeposits 3\n# TYPE om counter\nom_total 4\nom_created 1.7e9\n");
        assert_eq!(find(&families, "deposits").kind, Kind::Counter);
        assert_eq!(find(&families, "om_total").kind, Kind::Counter);
        assert!(families.iter().all(|f| f.name != "om_created"));
    }

    #[test]
    fn undeclared_samples_are_gauges() {
        let families = parse("plain 1\n");
        assert_eq!(find(&families, "plain").kind, Kind::Gauge);
    }

    #[test]
    fn histograms_are_assembled_per_label_set() {
        let text = "# TYPE lat histogram\n\
            lat_bucket{route=\"a\",le=\"0.5\"} 1\n\
            lat_bucket{route=\"a\",le=\"1\"} 3\n\
            lat_bucket{route=\"a\",le=\"+Inf\"} 4\n\
            lat_sum{route=\"a\"} 2.5\n\
            lat_count{route=\"a\"} 4\n\
            lat_bucket{route=\"b\",le=\"+Inf\"} 1\n\
            lat_sum{route=\"b\"} 0.1\n\
            lat_count{route=\"b\"} 1\n";
        let families = parse(text);
        let f = find(&families, "lat");
        assert_eq!(f.kind, Kind::Histogram);
        assert_eq!(f.series.len(), 2);
        assert_eq!(f.series[0].labels["route"], "a");
        assert_eq!(
            f.series[0].value,
            Value::Histogram {
                buckets: vec![(0.5, 1), (1.0, 3)],
                sum: 2.5,
                count: 4
            }
        );
        assert_eq!(
            f.series[1].value,
            Value::Histogram {
                buckets: vec![],
                sum: 0.1,
                count: 1
            }
        );
    }

    #[test]
    fn a_histogram_whose_counts_fall_is_dropped() {
        let text = "# TYPE h histogram\nh_bucket{le=\"1\"} 5\nh_bucket{le=\"2\"} 3\nh_bucket{le=\"+Inf\"} 5\nh_sum 1\nh_count 5\n";
        assert!(parse(text).is_empty());
    }

    #[test]
    fn summaries_carry_quantiles() {
        let text = "# TYPE s summary\ns{quantile=\"0.9\"} 9\ns{quantile=\"0.5\"} 5\ns_sum 100\ns_count 20\n";
        let families = parse(text);
        let f = find(&families, "s");
        assert_eq!(f.kind, Kind::Summary);
        assert_eq!(
            f.series[0].value,
            Value::Summary {
                quantiles: vec![(0.5, 5.0), (0.9, 9.0)],
                sum: 100.0,
                count: 20
            }
        );
    }

    #[test]
    fn non_finite_values_and_garbage_are_skipped() {
        let families = parse("# TYPE g gauge\ng NaN\ng +Inf\nnot a sample\ng{broken 1\nok 2\n");
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].name, "ok");
    }
}
