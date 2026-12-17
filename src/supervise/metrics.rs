//! Merges the worker child's `/metrics` into the web child's, under `--role all`, so the one
//! scrape target an operator already has keeps every series. Every sample gets a `role`
//! label (`web` or `worker`), which keeps the two processes' series of one family apart.

/// One metric family as exposed: its `# HELP` / `# TYPE` / `# UNIT` lines and its samples.
struct Family {
    name: String,
    meta: Vec<String>,
    samples: Vec<String>,
}

/// Splits an OpenMetrics (or Prometheus text) exposition into families, in order. A sample
/// belongs to the family whose metadata came last; `# EOF` and blank lines are dropped.
fn families(text: &str) -> Vec<Family> {
    let mut out: Vec<Family> = Vec::new();
    for line in text.lines() {
        if line.is_empty() || line == "# EOF" {
            continue;
        }
        if let Some(rest) = line.strip_prefix("# ") {
            let name = rest.split_whitespace().nth(1).unwrap_or_default();
            match out.last_mut() {
                Some(f) if f.name == name && f.samples.is_empty() => f.meta.push(line.into()),
                _ => out.push(Family {
                    name: name.to_string(),
                    meta: vec![line.into()],
                    samples: Vec::new(),
                }),
            }
            continue;
        }
        match out.last_mut() {
            Some(f) => f.samples.push(line.into()),
            None => out.push(Family {
                name: String::new(),
                meta: Vec::new(),
                samples: vec![line.into()],
            }),
        }
    }
    out
}

/// `sample` with `role="<role>"` as its first label.
fn with_role(sample: &str, role: &str) -> String {
    let name_end = sample
        .find(|c: char| c == '{' || c.is_whitespace())
        .unwrap_or(sample.len());
    let (name, rest) = sample.split_at(name_end);
    match rest.strip_prefix('{') {
        Some(labels) if labels.starts_with('}') => format!("{name}{{role=\"{role}\"{labels}"),
        Some(labels) => format!("{name}{{role=\"{role}\",{labels}"),
        None => format!("{name}{{role=\"{role}\"}}{rest}"),
    }
}

/// The web exposition with the worker's merged in: one block per family (the web's
/// metadata, else the worker's), each sample labelled with its role, then `# EOF`.
pub fn merge(web: &str, worker: &str) -> String {
    let mut merged = families(web);
    for f in &mut merged {
        f.samples = f.samples.iter().map(|s| with_role(s, "web")).collect();
    }
    for f in families(worker) {
        let samples = f.samples.iter().map(|s| with_role(s, "worker"));
        match merged.iter_mut().find(|m| m.name == f.name) {
            Some(m) => m.samples.extend(samples),
            None => merged.push(Family {
                name: f.name,
                meta: f.meta,
                samples: samples.collect(),
            }),
        }
    }
    let mut out = String::new();
    for f in merged {
        for line in f.meta.iter().chain(&f.samples) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("# EOF\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_families_and_labels_every_sample_with_its_role() {
        let web = "# HELP axl_leader Leader.\n# TYPE axl_leader gauge\naxl_leader 0\n\
                   # HELP axl_http_requests Requests.\n# TYPE axl_http_requests counter\n\
                   axl_http_requests_total{route=\"/ui\"} 3\n# EOF\n";
        let worker = "# HELP axl_leader Leader.\n# TYPE axl_leader gauge\naxl_leader 1\n\
                      # HELP axl_tick_seconds Ticks.\n# TYPE axl_tick_seconds histogram\n\
                      axl_tick_seconds_bucket{loop=\"wake\",le=\"1\"} 2\naxl_tick_seconds_count{} 2\n# EOF\n";
        let merged = merge(web, worker);
        assert_eq!(
            merged,
            "# HELP axl_leader Leader.\n# TYPE axl_leader gauge\naxl_leader{role=\"web\"} 0\n\
             axl_leader{role=\"worker\"} 1\n\
             # HELP axl_http_requests Requests.\n# TYPE axl_http_requests counter\n\
             axl_http_requests_total{role=\"web\",route=\"/ui\"} 3\n\
             # HELP axl_tick_seconds Ticks.\n# TYPE axl_tick_seconds histogram\n\
             axl_tick_seconds_bucket{role=\"worker\",loop=\"wake\",le=\"1\"} 2\n\
             axl_tick_seconds_count{role=\"worker\"} 2\n# EOF\n"
        );
        assert_eq!(merged.matches("# EOF").count(), 1);
    }

    #[test]
    fn an_unreachable_worker_leaves_the_web_series_labelled() {
        let merged = merge("# TYPE a gauge\na 1\n# EOF\n", "");
        assert_eq!(merged, "# TYPE a gauge\na{role=\"web\"} 1\n# EOF\n");
    }
}
