use std::collections::HashMap;

fn suffixes(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('/')
        .map(|(at, _)| &path[at + 1..])
        .chain([path])
}
pub fn short_labels<'a>(paths: impl IntoIterator<Item = &'a str>) -> HashMap<String, String> {
    let paths: std::collections::HashSet<_> = paths.into_iter().collect();
    let mut counts = HashMap::new();
    for path in &paths {
        for suffix in suffixes(path) {
            *counts.entry(suffix).or_insert(0usize) += 1;
        }
    }
    paths
        .into_iter()
        .map(|path| {
            let label = suffixes(path).find(|s| counts[s] == 1).unwrap_or(path);
            (path.to_owned(), label.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_place_labels() {
        for pairs in [
            vec![("src/a/mod.rs", "a/mod.rs"), ("src/b/mod.rs", "b/mod.rs")],
            vec![("src/bot/commands.ts", "commands.ts")],
            vec![("x.rs", "x.rs"), ("y/z.rs", "z.rs")],
            vec![("b.rs", "b.rs"), ("a/b.rs", "a/b.rs")],
        ] {
            let labels = short_labels(pairs.iter().cycle().take(pairs.len() * 2).map(|p| p.0));
            for (path, label) in pairs {
                assert_eq!(labels[path], label);
            }
        }
    }
}
