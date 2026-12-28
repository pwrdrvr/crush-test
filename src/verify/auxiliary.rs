use super::*;

type Trials<'a> = BTreeMap<&'a str, &'a Value>;
const ID: &str = "pair panel series block arm";

pub(super) fn check(
    files: &Files,
    rows: &[Value],
    pairs: &[Value],
    proof: &evidence::Proof,
) -> Result<()> {
    let mut trials = Trials::new();
    for r in rows {
        trials.insert(label(r, "trace_sha256")?, r);
    }
    evidence::workers(files, proof)?;
    if files.has("deadlines.csv") {
        deadlines(files, &trials)?;
    }
    if files.has("backlog.csv") || files.has("backlog.svg") {
        backlog(files, &trials)?;
    }
    if files.has("lane-spread.csv") || files.has("lane-spread.svg") {
        spread(files, &trials)?;
    }
    if files.has("historical.csv") {
        statistics::history(files, rows)?;
    }
    if files.has("crossover.svg") {
        super::charts::rates(files, pairs)?;
    }
    if files.has("transport.csv") {
        transport(files, &trials)?;
    }
    for name in files.0.keys().filter(|k| k.ends_with("-intervals.csv")) {
        intervals(&files.rows(name)?, &trials).with_context(|| format!("invalid {name}"))?;
    }
    Ok(())
}

fn deadlines(files: &Files, trials: &Trials) -> Result<()> {
    let mut expected = trials.clone();
    expected.retain(|_, r| r["rate"] != 0 && r["deadline_misses"] != 0);
    for d in files.rows("deadlines.csv")? {
        let r = expected
            .remove(label(&d, "trace_sha256")?)
            .context("unmatched late replies")?;
        same(&d, r, ID)?;
        same(&d, r, "route deadline_us deadline_misses")?;
        let n = count(r, "deadline_misses")?;
        let lanes = count(r, "lanes")?;
        let late = count(r, "late_starts")?;
        let c = |k| count(&d, k);
        let slow = c("exchange_over_budget")?;
        let linked = c("linked_misses")?;
        let longest = c("longest_chain")?;
        let mut elapsed = 0.;
        for k in [
            "producer_total_ms",
            "prior_reply_total_ms",
            "ready_to_send_total_ms",
            "exchange_total_ms",
        ] {
            let ms = number(&d, k)?;
            ensure!(ms >= 0., "negative phase duration");
            elapsed += (ms * 1e6).round_ties_even();
        }
        ensure!(
            c("before_release")? + c("waiting_for_lane")? + c("dispatch")? + c("after_write")? == n
                && late + c("after_write")? == n
                && elapsed > n as f64 * number(r, "deadline_us")? * 1000.
                && (1..=n).contains(&c("most_in_one_second")?)
                && c("start_99_ns")? + c("span_99_ns")? < count(r, "seconds")? * 1_000_000_000
                && (1..=n.min(lanes)).contains(&c("lanes_in_span")?)
                && c("waiting_for_lane")? <= c("waited")?
                && c("waited")? <= n,
            "deadline decomposition"
        );
        let spans = c("slow_send_span_ns")? + c("slow_end_span_ns")?;
        ensure!(
            slow <= n
                && (slow > 0) == (number(r, "http_max_us")? > number(r, "deadline_us")?)
                && (u64::from(slow > 0)..=slow.min(lanes)).contains(&c("slow_exchange_lanes")?)
                && (slow >= 2 || spans == 0)
                && c("linked_late_starts")? <= linked.min(late)
                && linked <= (n - slow).min(c("waited")?)
                && if slow == 0 {
                    longest == 0 && linked == 0
                } else {
                    (1..=linked + 1).contains(&longest)
                        && linked <= slow.saturating_mul(longest - 1)
                },
            "deadline chains"
        );
    }
    ensure!(expected.is_empty(), "missing scheduled deadlines");
    Ok(())
}

fn by_trace(rows: &[Value]) -> Result<BTreeMap<&str, Vec<&Value>>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for r in rows {
        groups.entry(label(r, "trace_sha256")?).or_default().push(r);
    }
    ensure!(!groups.is_empty(), "empty analysis");
    Ok(groups)
}

fn backlog(files: &Files, trials: &Trials) -> Result<()> {
    let samples = files.rows("backlog.csv")?;
    let groups = by_trace(&samples)?;
    let setting = |r: &Value| {
        (
            r["pair"].to_string(),
            r["panel"].to_string(),
            r["rate"].to_string(),
        )
    };
    let mut selected = BTreeSet::new();
    for (&sha, excerpt) in &groups {
        let r = trials.get(sha).context("unmatched queue trace")?;
        selected.insert(setting(r));
        zoom(r, excerpt)?;
    }
    ensure!(
        trials
            .iter()
            .all(|(sha, r)| !selected.contains(&setting(r)) || groups.contains_key(sha)),
        "missing queue trace"
    );
    if files.has("backlog.svg") {
        super::charts::queue(files, &groups)?;
    }
    Ok(())
}

fn zoom(r: &Value, excerpt: &[&Value]) -> Result<()> {
    ensure!(r["rate"] != 0, "invalid backlog trial");
    let mut peak = None;
    for &s in excerpt {
        let n = count(s, "outstanding")?;
        if peak.is_none_or(|(high, _)| n > high) {
            peak = Some((n, count(s, "end_ms")?));
        }
    }
    let (_, center) = peak.context("empty backlog excerpt")?;
    let start = center.saturating_sub(60).max(1);
    let end = (center + 60).min(count(r, "seconds")? * 1000);
    ensure!(
        start <= end && excerpt.len() as u64 == end - start + 1,
        "incomplete backlog excerpt"
    );
    let mut prev = [0; 3];
    let mut misses = 0;
    for (ms, &s) in (start..=end).zip(excerpt) {
        same(s, r, ID)?;
        let c = |k| count(s, k);
        let offered = c("offered_ms")?;
        let released = c("released_ms")?;
        let dropped = c("dropped_ms")?;
        let sent = c("sent_ms")?;
        let correct = c("correct_ms")?;
        let due = c("misses_due_ms")?;
        let a = c("awaiting_release")?;
        let b = c("awaiting_send")?;
        let active = c("in_flight")?;
        misses += due;
        ensure!(
            c("end_ms")? == ms
                && s["relative_ms"] == ms as i64 - center as i64
                && due <= offered
                && dropped <= released
                && active <= count(r, "lanes")?
                && c("outstanding")? == a + b + active,
            "impossible backlog sample"
        );
        if ms > start || ms == 1 {
            ensure!(
                a + released == prev[0] + offered
                    && b + dropped + sent == prev[1] + released
                    && active + correct == prev[2] + sent,
                "inconsistent backlog flow"
            );
        }
        prev = [a, b, active];
    }
    ensure!(misses <= count(r, "deadline_misses")?, "excess misses");
    Ok(())
}

fn spread(files: &Files, trials: &Trials) -> Result<()> {
    let mut expected = trials.clone();
    expected.retain(|_, r| r["mode"] == "capacity");
    let rows = files.rows("lane-spread.csv")?;
    for s in &rows {
        let r = expected
            .remove(label(s, "trace_sha256")?)
            .context("wrong lane trial")?;
        same(s, r, ID)?;
        let even = bins(s, "even")?;
        let odd = bins(s, "odd")?;
        let window = bins(r, "per_second")?;
        ensure!(
            even.len() == window.len()
                && odd.len() == window.len()
                && even
                    .iter()
                    .zip(&odd)
                    .zip(window)
                    .all(|((&a, &b), v)| a > 0 && b > 0 && a + b == v),
            "lane bins disagree with window"
        );
        let slow = even.iter().enumerate().min_by_key(|(_, v)| *v).unwrap().0;
        let fast = even
            .iter()
            .enumerate()
            .rev()
            .max_by_key(|(_, v)| *v)
            .unwrap()
            .0;
        ensure!(
            s["fast_second"] == fast + 1
                && s["slow_second"] == slow + 1
                && count(s, "odd_lanes_slower")? <= count(s, "odd_lanes")?
                && s["odd_lanes"] == count(r, "lanes")? / 2,
            "invalid lane selection"
        );
        for (k, bins) in [("even_dip_pct", even), ("odd_dip_pct", odd)] {
            derived(s, k, 100. * (1. - bins[slow] as f64 / bins[fast] as f64))?;
        }
    }
    ensure!(
        !rows.is_empty() && expected.is_empty(),
        "missing pressure traces"
    );
    if files.has("lane-spread.svg") {
        super::charts::lanes(files, &rows)?;
    }
    Ok(())
}

fn intervals(rows: &[Value], trials: &Trials) -> Result<()> {
    for (sha, pieces) in by_trace(rows)? {
        let r = trials.get(sha).context("unknown interval trace")?;
        let mut last = 0;
        let mut offered = 0u64;
        let mut correct = 0u64;
        let ranks = ["p50_us", "p95_us", "p99_us", "p999_us"];
        let mut bounds = [(f64::INFINITY, 0f64); 4];
        for piece in pieces {
            same(piece, r, "panel series block arm")?;
            let end = count(piece, "due_to_s")?;
            ensure!(
                piece["due_from_s"] == last && last < end,
                "overlapping or missing interval"
            );
            last = end;
            let n = count(piece, "correct")?;
            let k = count(piece, "offered")?;
            ensure!(
                n <= k && k <= count(r, "offered")? && last <= count(r, "seconds")?,
                "invalid interval counts"
            );
            offered += k;
            correct += n;
            if n > 0 {
                let mut prev = 0.;
                for (rank, (lo, hi)) in ranks.iter().zip(&mut bounds) {
                    let v = number(piece, rank)?;
                    ensure!(v >= prev, "interval percentile order");
                    *lo = lo.min(v);
                    *hi = hi.max(v);
                    prev = v;
                }
            }
        }
        ensure!(
            r["seconds"] == last && r["offered"] == offered && r["correct"] == correct,
            "incomplete interval coverage"
        );
        for (rank, (lo, hi)) in ranks.iter().zip(bounds) {
            ensure!(
                (lo..=hi).contains(&number(r, &format!("latency_{rank}"))?),
                "impossible interval distribution"
            );
        }
    }
    Ok(())
}

fn transport(files: &Files, trials: &Trials) -> Result<()> {
    let mut timings = BTreeMap::<_, Vec<_>>::new();
    let rows = files.rows("transport.csv")?;
    for t in &rows {
        let sha = label(t, "sha256")?;
        let r = trials.get(sha).context("unknown transfer")?;
        ensure!(
            count(r, "trace_bytes")? == count(t, "size")? && number(t, "seconds")? > 0.,
            "wrong transfer"
        );
        timings
            .entry((sha, count(t, "index")?))
            .or_default()
            .push(label(t, "mode")?);
    }
    ensure!(
        !timings.is_empty()
            && timings
                .values()
                .all(|m| m == &["s3", "ssm"] || m == &["ssm", "s3"]),
        "missing transport"
    );
    Ok(())
}
