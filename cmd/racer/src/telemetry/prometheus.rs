//! Prometheus exposition through `prometheus-client`.
//!
//! Racer keeps its sharded atomics as the source of truth. The existing
//! fixed-schema writers produce a bounded snapshot, and a custom collector
//! parses that snapshot into metric families and encodes them with
//! `prometheus-client`. This keeps the per-worker shards and their lock-free
//! updates while giving scrapes one standard encoder for names, labels, and
//! values.

use std::collections::HashMap;
use std::fmt::Write;

use prometheus_client::collector::Collector;
use prometheus_client::encoding::DescriptorEncoder;
use prometheus_client::encoding::NoLabelSet;
use prometheus_client::metrics::MetricType;
use prometheus_client::registry::Registry;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Counter,
    Gauge,
    Histogram,
}

type ParsedSample = (String, Vec<(String, String)>, String);

#[derive(Debug)]
struct Sample {
    labels: Vec<(String, String)>,
    value: String,
}

#[derive(Debug)]
struct HistogramSeries {
    labels: Vec<(String, String)>,
    buckets: Vec<(f64, u64)>,
    sum: f64,
    count: u64,
}

#[derive(Debug)]
struct Family {
    name: String,
    kind: Kind,
    samples: Vec<Sample>,
    histograms: Vec<HistogramSeries>,
}

#[derive(Debug)]
struct Snapshot {
    families: Vec<Family>,
}

impl Collector for Snapshot {
    fn encode(&self, mut encoder: DescriptorEncoder) -> Result<(), std::fmt::Error> {
        for family in &self.families {
            match family.kind {
                Kind::Counter => {
                    let (descriptor, _) = counter_descriptor(&family.name);
                    let mut metrics =
                        encoder.encode_descriptor(descriptor, "", None, MetricType::Counter)?;
                    for sample in &family.samples {
                        let value = sample.value.parse::<u64>().unwrap_or(0);
                        if sample.labels.is_empty() {
                            metrics.encode_counter::<NoLabelSet, _, u64>(&value, None)?;
                        } else {
                            let mut metric = metrics.encode_family(&sample.labels)?;
                            metric.encode_counter::<NoLabelSet, _, u64>(&value, None)?;
                        }
                    }
                }
                Kind::Gauge => {
                    let mut metrics =
                        encoder.encode_descriptor(&family.name, "", None, MetricType::Gauge)?;
                    for sample in &family.samples {
                        if sample.labels.is_empty() {
                            encode_gauge_value(&mut metrics, &sample.value)?;
                        } else {
                            let mut metric = metrics.encode_family(&sample.labels)?;
                            encode_gauge_value(&mut metric, &sample.value)?;
                        }
                    }
                }
                Kind::Histogram => {
                    let mut metrics =
                        encoder.encode_descriptor(&family.name, "", None, MetricType::Histogram)?;
                    for series in &family.histograms {
                        let mut previous = 0;
                        let buckets: Vec<(f64, u64)> = series
                            .buckets
                            .iter()
                            .map(|(bound, count)| {
                                let delta = count.saturating_sub(previous);
                                previous = *count;
                                (*bound, delta)
                            })
                            .collect();
                        if series.labels.is_empty() {
                            metrics.encode_histogram::<NoLabelSet>(
                                series.sum,
                                series.count,
                                &buckets,
                                None,
                            )?;
                        } else {
                            let mut metric = metrics.encode_family(&series.labels)?;
                            metric.encode_histogram::<NoLabelSet>(
                                series.sum,
                                series.count,
                                &buckets,
                                None,
                            )?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn encode_gauge_value(
    metric: &mut prometheus_client::encoding::MetricEncoder<'_>,
    value: &str,
) -> Result<(), std::fmt::Error> {
    match value.parse::<u64>() {
        Ok(value) if value <= i64::MAX as u64 => metric.encode_gauge(&value),
        _ => metric.encode_gauge(&value.parse::<f64>().unwrap_or(0.0)),
    }
}

fn counter_descriptor(name: &str) -> (&str, bool) {
    match name.strip_suffix("_total") {
        Some(base) => (base, true),
        None => (name, false),
    }
}

/// Render one metrics snapshot through `prometheus-client`.
pub(crate) fn render(metrics: &crate::telemetry::Metrics) -> String {
    let mut raw = String::new();
    if metrics.write_raw(&mut raw).is_err() {
        return raw;
    }
    render_text(&raw)
}

/// Render a fixed-schema snapshot produced by one of Racer's metric writers.
pub(crate) fn render_text(raw: &str) -> String {
    let families = parse(raw);
    let mut type_names = HashMap::new();
    let mut sample_names = HashMap::new();
    for family in &families {
        match family.kind {
            Kind::Counter => {
                let (descriptor, stripped) = counter_descriptor(&family.name);
                type_names.insert(descriptor.to_owned(), family.name.clone());
                if stripped {
                    sample_names.insert(family.name.clone(), family.name.clone());
                } else {
                    sample_names.insert(format!("{}_total", family.name), family.name.clone());
                }
            }
            Kind::Gauge => {
                type_names.insert(family.name.clone(), family.name.clone());
                sample_names.insert(family.name.clone(), family.name.clone());
            }
            Kind::Histogram => {
                type_names.insert(family.name.clone(), family.name.clone());
                for suffix in ["bucket", "sum", "count"] {
                    sample_names.insert(
                        format!("{}_{suffix}", family.name),
                        format!("{}_{suffix}", family.name),
                    );
                }
            }
        }
    }
    let snapshot = Snapshot { families };
    let mut registry = Registry::default();
    registry.register_collector(Box::new(snapshot));
    let mut encoded = String::new();
    if prometheus_client::encoding::text::encode(&mut encoded, &registry).is_err() {
        return raw.to_owned();
    }
    rewrite(encoded, &type_names, &sample_names)
}

fn rewrite(
    encoded: String,
    type_names: &HashMap<String, String>,
    sample_names: &HashMap<String, String>,
) -> String {
    let mut out = String::with_capacity(encoded.len());
    for line in encoded.lines() {
        if line.starts_with("# HELP ") || line == "# EOF" {
            continue;
        }
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            let mut parts = rest.splitn(2, ' ');
            let name = parts.next().unwrap_or_default();
            let kind = parts.next().unwrap_or_default();
            let original = type_names.get(name).map_or(name, String::as_str);
            let _ = writeln!(out, "# TYPE {original} {kind}");
            continue;
        }
        if line.starts_with('#') {
            let _ = writeln!(out, "{line}");
            continue;
        }
        let split = line.find(['{', ' ']).unwrap_or(line.len());
        let (name, rest) = line.split_at(split);
        let original = sample_names.get(name).map_or(name, String::as_str);
        let _ = writeln!(out, "{original}{rest}");
    }
    out
}

fn parse(raw: &str) -> Vec<Family> {
    let mut types: HashMap<&str, Kind> = HashMap::new();
    let mut order = Vec::new();
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            let mut parts = rest.splitn(2, ' ');
            let name = parts.next().unwrap_or_default();
            let kind = match parts.next().unwrap_or_default() {
                "counter" => Kind::Counter,
                "histogram" => Kind::Histogram,
                _ => Kind::Gauge,
            };
            if !types.contains_key(name) {
                order.push(name.to_owned());
            }
            types.insert(name, kind);
        }
    }
    let mut families: Vec<Family> = order
        .into_iter()
        .map(|name| Family {
            kind: types[&name.as_str()],
            name,
            samples: Vec::new(),
            histograms: Vec::new(),
        })
        .collect();
    let index: HashMap<String, usize> = families
        .iter()
        .enumerate()
        .map(|(index, family)| (family.name.clone(), index))
        .collect();
    for line in raw.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let Some((name, labels, value)) = parse_sample(line) else {
            continue;
        };
        if let Some(&family) = index.get(name.as_str()) {
            families[family].samples.push(Sample { labels, value });
            continue;
        }
        let (base, suffix) = match name.rsplit_once('_') {
            Some((base, suffix)) => (base, suffix),
            None => continue,
        };
        let Some(&family) = index.get(base) else {
            continue;
        };
        if families[family].kind != Kind::Histogram {
            continue;
        }
        let mut bound = None;
        let labels: Vec<(String, String)> = labels
            .into_iter()
            .filter(|(key, value)| {
                if key == "le" {
                    bound = Some(if value == "+Inf" {
                        f64::MAX
                    } else {
                        value.parse().unwrap_or(0.0)
                    });
                    false
                } else {
                    true
                }
            })
            .collect();
        let series = histogram_series(&mut families[family].histograms, labels);
        match suffix {
            "bucket" => {
                series
                    .buckets
                    .push((bound.unwrap_or(f64::MAX), value.parse().unwrap_or(0)));
            }
            "sum" => series.sum = value.parse().unwrap_or(0.0),
            "count" => series.count = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    families
}

fn histogram_series(
    series: &mut Vec<HistogramSeries>,
    labels: Vec<(String, String)>,
) -> &mut HistogramSeries {
    if let Some(index) = series.iter().position(|item| item.labels == labels) {
        return &mut series[index];
    }
    series.push(HistogramSeries {
        labels,
        buckets: Vec::new(),
        sum: 0.0,
        count: 0,
    });
    series.last_mut().unwrap()
}

fn parse_sample(line: &str) -> Option<ParsedSample> {
    let split = line.find(['{', ' '])?;
    if line.as_bytes()[split] == b' ' {
        let name = line[..split].to_owned();
        let value = line[split + 1..].trim().to_owned();
        return Some((name, Vec::new(), value));
    }
    let name = line[..split].to_owned();
    let bytes = line.as_bytes();
    let mut end = split + 1;
    let mut quoted = false;
    let mut escaped = false;
    while end < bytes.len() {
        let byte = bytes[end];
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if byte == b'}' && !quoted {
            break;
        }
        end += 1;
    }
    if end >= bytes.len() {
        return None;
    }
    let labels = parse_labels(&line[split + 1..end]);
    let value = line[end + 1..].trim().to_owned();
    Some((name, labels, value))
}

fn parse_labels(text: &str) -> Vec<(String, String)> {
    let bytes = text.as_bytes();
    let mut labels = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        while at < bytes.len() && (bytes[at] == b',' || bytes[at] == b' ') {
            at += 1;
        }
        if at >= bytes.len() {
            break;
        }
        let key_start = at;
        while at < bytes.len() && bytes[at] != b'=' {
            at += 1;
        }
        let key = text[key_start..at].to_owned();
        if at >= bytes.len() || bytes[at] != b'=' {
            break;
        }
        at += 1;
        if at >= bytes.len() || bytes[at] != b'"' {
            break;
        }
        at += 1;
        let mut value = String::new();
        while at < bytes.len() {
            match bytes[at] {
                b'\\' => {
                    value.push('\\');
                    at += 1;
                    if at >= bytes.len() {
                        break;
                    }
                    value.push(bytes[at] as char);
                    at += 1;
                }
                b'"' => {
                    at += 1;
                    break;
                }
                other => {
                    value.push(other as char);
                    at += 1;
                }
            }
        }
        labels.push((key, value));
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_round_trip_escapes_and_histograms() {
        let raw = r#"# TYPE requests counter
requests{path="a\\b\"c"} 3
# TYPE latency histogram
latency_bucket{le="0.001"} 1
latency_bucket{le="+Inf"} 2
latency_sum 0.5
latency_count 2
"#;
        let text = render_text(raw);
        assert!(text.contains(r#"requests{path="a\\b\"c"} 3"#), "{text}");
        assert!(text.contains("# TYPE latency histogram\n"), "{text}");
        assert!(text.contains("latency_bucket{le=\"+Inf\"} 2\n"), "{text}");
        assert!(!text.contains("# HELP"));
        assert!(!text.contains("# EOF"));
    }

    #[test]
    fn counter_names_keep_their_total_suffix() {
        let raw = "# TYPE a_total counter\na_total 1\n\
                   # TYPE b counter\nb 2\n";
        let text = render_text(raw);
        assert!(
            text.contains("# TYPE a_total counter\na_total 1\n"),
            "{text}"
        );
        assert!(text.contains("# TYPE b counter\nb 2\n"), "{text}");
        assert!(!text.contains("b_total"));
    }
}
