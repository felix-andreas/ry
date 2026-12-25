// Many small tables: the rows of one kind totalled per tag in a sorted map, 500 rows at a time,
// 5,000 times.
mod harness;

use harness::measure;
use std::collections::BTreeMap;
use std::hint::black_box;

fn totals(tag: &[String], kind: &[&str], value: &[f64]) -> Vec<f64> {
    let mut totals: BTreeMap<&str, f64> = BTreeMap::new();
    for ((tag, &kind), &value) in tag.iter().zip(kind).zip(value) {
        if kind == "A" {
            *totals.entry(tag).or_insert(0.0) += value;
        }
    }
    totals.into_values().collect()
}

fn report(tag: &[String], kind: &[&str], value: &[f64], days: usize) -> f64 {
    let mut weighted = 0.0;
    for day in 1..=days {
        let shifted: Vec<f64> = value.iter().map(|value| value + day as f64).collect();
        let amounts = totals(tag, kind, &shifted);
        weighted += amounts.iter().enumerate().map(|(index, amount)| amount * (index + 1) as f64).sum::<f64>();
    }
    weighted
}

fn main() {
    let tag: Vec<String> = (1..=500).map(|id| format!("t{:03}", id % 100)).collect();
    let kind: Vec<&str> = (1..=500).map(|id| if id % 3 == 0 { "B" } else { "A" }).collect();
    let value: Vec<f64> = (1..=500).map(|id| (id % 17) as f64 / 8.0).collect();
    measure("small_totals", || report(black_box(&tag), black_box(&kind), black_box(&value), 5000));
}
