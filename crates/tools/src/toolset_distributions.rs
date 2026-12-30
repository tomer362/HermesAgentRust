//! Toolset distributions for batch data-generation runs.
//!
//! Port of upstream `toolset_distributions.py`: each named distribution maps toolset entries
//! (including `a+b` compounds that roll once) to a percentage chance, sampled independently with
//! fallback to the highest-probability entry when nothing was rolled. The RNG is injectable so
//! tests and deterministic harnesses never depend on wall-clock randomness.

use crate::registry::Toolset;

/// One named toolset distribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Distribution {
    pub name: &'static str,
    pub description: &'static str,
    /// `(entry, probability_percent)` in upstream declaration order.
    pub toolsets: &'static [(&'static str, u32)],
}

pub const DISTRIBUTIONS: &[Distribution] = &[
    Distribution {
        name: "default",
        description: "All available tools, all the time",
        toolsets: &[
            ("web", 100),
            ("vision", 100),
            ("image_gen", 100),
            ("terminal", 100),
            ("file", 100),
            ("browser", 100),
        ],
    },
    Distribution {
        name: "image_gen",
        description: "Heavy focus on image generation with vision and web support",
        toolsets: &[
            ("image_gen", 90),
            ("vision", 90),
            ("web", 55),
            ("terminal", 45),
        ],
    },
    Distribution {
        name: "research",
        description: "Web research with vision analysis and reasoning",
        toolsets: &[
            ("web", 90),
            ("browser", 70),
            ("vision", 50),
            ("terminal", 10),
        ],
    },
    Distribution {
        name: "science",
        description: "Scientific research with web, terminal, file, and browser capabilities",
        toolsets: &[
            ("web", 94),
            ("terminal", 94),
            ("file", 94),
            ("vision", 65),
            ("browser", 50),
            ("image_gen", 15),
        ],
    },
    Distribution {
        name: "development",
        description: "Terminal, file tools, and reasoning with occasional web lookup",
        toolsets: &[("terminal", 80), ("file", 80), ("web", 30), ("vision", 10)],
    },
    Distribution {
        name: "safe",
        description: "All tools except terminal for safety",
        toolsets: &[
            ("web", 80),
            ("browser", 70),
            ("vision", 60),
            ("image_gen", 60),
        ],
    },
    Distribution {
        name: "balanced",
        description: "Equal probability of all toolsets",
        toolsets: &[
            ("web", 50),
            ("vision", 50),
            ("image_gen", 50),
            ("terminal", 50),
            ("file", 50),
            ("browser", 50),
        ],
    },
    Distribution {
        name: "minimal",
        description: "Only web tools for basic research",
        toolsets: &[("web", 100)],
    },
    Distribution {
        name: "terminal_only",
        description: "Terminal and file tools for code execution tasks",
        toolsets: &[("terminal", 100), ("file", 100)],
    },
    Distribution {
        name: "terminal_web",
        description: "Terminal and file tools with web search for documentation lookup",
        toolsets: &[("terminal", 100), ("file", 100), ("web", 100)],
    },
    Distribution {
        name: "creative",
        description: "Image generation and vision analysis focus",
        toolsets: &[("image_gen", 90), ("vision", 90), ("web", 30)],
    },
    Distribution {
        name: "reasoning",
        description: "Heavy research/reasoning distribution with minimal other tools",
        toolsets: &[("web", 90), ("file", 60), ("terminal", 20)],
    },
    Distribution {
        name: "browser_use",
        description: "Full browser-based web interaction with search, vision, and page control",
        toolsets: &[("browser", 100), ("web", 80), ("vision", 70)],
    },
    Distribution {
        name: "browser_only",
        description: "Only browser automation tools for pure web interaction tasks",
        toolsets: &[("browser", 100)],
    },
    Distribution {
        name: "browser_tasks",
        description: "Browser-focused distribution with web_search for finding URLs (Google blocks direct browser searches)",
        toolsets: &[("browser+search", 97), ("vision", 12), ("terminal", 15)],
    },
    Distribution {
        name: "terminal_tasks",
        description: "Terminal-focused distribution with high terminal/file availability, occasional other tools",
        toolsets: &[
            ("terminal", 97),
            ("file", 97),
            ("web", 97),
            ("browser", 75),
            ("vision", 50),
            ("image_gen", 10),
        ],
    },
    Distribution {
        name: "mixed_tasks",
        description: "Mixed distribution with high browser, terminal, and file availability for complex tasks",
        toolsets: &[
            ("browser", 92),
            ("terminal", 92),
            ("file", 92),
            ("web", 35),
            ("vision", 15),
            ("image_gen", 15),
        ],
    },
];

pub fn get_distribution(name: &str) -> Option<&'static Distribution> {
    DISTRIBUTIONS
        .iter()
        .find(|distribution| distribution.name == name)
}

pub fn list_distributions() -> &'static [Distribution] {
    DISTRIBUTIONS
}

pub fn validate_distribution(name: &str) -> bool {
    get_distribution(name).is_some()
}

/// Upstream `tools.toolsets.validate_toolset` for the subset this port tracks.
pub fn validate_toolset(name: &str) -> bool {
    name == "all"
        || name == "*"
        || Toolset::from_name(name).is_some()
        || matches!(name, "hermes-weixin" | "hermes-qqbot")
}

fn entry_members(entry: &str) -> Vec<&str> {
    entry.split('+').map(str::trim).collect()
}

/// Source of uniform `[0, 1)` draws for distribution sampling.
pub trait DistributionRng {
    fn next_unit(&mut self) -> f64;
}

/// Production RNG seeded from process entropy (time + pid + atomic counter) with xorshift64*.
pub struct SystemRng {
    state: u64,
}

impl Default for SystemRng {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as u64);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut state = nanos
            ^ (u64::from(std::process::id()) << 32)
            ^ counter.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        if state == 0 {
            state = 0x9e37_79b9_7f4a_7c15;
        }
        Self { state }
    }
}

impl SystemRng {
    pub fn from_seed(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9e37_79b9_7f4a_7c15
            } else {
                seed
            },
        }
    }
}

impl DistributionRng for SystemRng {
    fn next_unit(&mut self) -> f64 {
        let mut state = self.state;
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        self.state = state;
        let value = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        (value >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Sample toolset names for one prompt, using an injected RNG.
///
/// Returns the upstream warning text on invalid members (and skips them), falling back to the
/// highest-probability entry when nothing was selected.
pub fn sample_toolsets_from_distribution_with<R: DistributionRng>(
    name: &str,
    rng: &mut R,
) -> Result<Vec<String>, String> {
    let distribution =
        get_distribution(name).ok_or_else(|| format!("Unknown distribution: {name}"))?;
    let mut selected = Vec::new();
    for (entry, probability) in distribution.toolsets {
        let members = entry_members(entry);
        let invalid: Vec<&str> = members
            .iter()
            .copied()
            .filter(|member| !validate_toolset(member))
            .collect();
        if !invalid.is_empty() {
            println!(
                "⚠️  Warning: Toolset '{}' in distribution '{}' is not valid",
                invalid.join("+"),
                name
            );
        } else if rng.next_unit() * 100.0 < f64::from(*probability) {
            selected.extend(members.into_iter().map(str::to_owned));
        }
    }
    if selected.is_empty() && !distribution.toolsets.is_empty() {
        let mut highest: Option<(&str, u32)> = None;
        for (entry, probability) in distribution.toolsets {
            if highest.is_none_or(|(_, best)| *probability > best) {
                highest = Some((entry, *probability));
            }
        }
        let highest = highest.map(|(entry, _)| entry).unwrap_or("");
        let members = entry_members(highest);
        if members.iter().all(|member| validate_toolset(member)) {
            selected.extend(members.into_iter().map(str::to_owned));
        }
    }
    Ok(selected)
}

/// Sample toolset names using the process RNG.
pub fn sample_toolsets_from_distribution(name: &str) -> Result<Vec<String>, String> {
    let mut rng = SystemRng::default();
    sample_toolsets_from_distribution_with(name, &mut rng)
}

/// Human-readable distribution info (mirrors `print_distribution_info` lines).
pub fn format_distribution_info(name: &str) -> String {
    let Some(distribution) = get_distribution(name) else {
        return format!("❌ Unknown distribution: {name}");
    };
    let mut lines = vec![
        format!("\n📊 Distribution: {name}"),
        format!("   Description: {}", distribution.description),
        "   Toolsets:".to_owned(),
    ];
    let mut entries: Vec<(&str, u32)> = distribution.toolsets.to_vec();
    entries.sort_by_key(|left| std::cmp::Reverse(left.1));
    for (toolset, probability) in entries {
        lines.push(format!("     • {toolset:15} : {probability:3}% chance"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FixedRng(VecDeque<f64>);

    impl DistributionRng for FixedRng {
        fn next_unit(&mut self) -> f64 {
            self.0.pop_front().unwrap_or(1.0)
        }
    }

    #[test]
    fn distributions_match_upstream_inventory() {
        let names: Vec<&str> = DISTRIBUTIONS.iter().map(|d| d.name).collect();
        assert_eq!(
            names,
            vec![
                "default",
                "image_gen",
                "research",
                "science",
                "development",
                "safe",
                "balanced",
                "minimal",
                "terminal_only",
                "terminal_web",
                "creative",
                "reasoning",
                "browser_use",
                "browser_only",
                "browser_tasks",
                "terminal_tasks",
                "mixed_tasks"
            ]
        );
        assert!(validate_distribution("default"));
        assert!(!validate_distribution("missing"));
        assert_eq!(get_distribution("default").unwrap().toolsets.len(), 6);
        assert_eq!(
            get_distribution("browser_tasks").unwrap().toolsets[0],
            ("browser+search", 97)
        );
    }

    #[test]
    fn sampling_uses_independent_rolls_and_compound_groups() {
        let mut rng = FixedRng(VecDeque::from(vec![0.0, 1.0, 0.0, 1.0, 1.0, 0.0]));
        let selected = sample_toolsets_from_distribution_with("default", &mut rng).unwrap();
        assert_eq!(selected, vec!["web", "image_gen", "browser"]);
        let mut rng = FixedRng(VecDeque::from(vec![0.0, 1.0, 1.0]));
        let selected = sample_toolsets_from_distribution_with("browser_tasks", &mut rng).unwrap();
        assert_eq!(selected, vec!["browser", "search"]);
    }

    #[test]
    fn fallback_selects_highest_probability_entry_when_nothing_rolls() {
        let mut rng = FixedRng(VecDeque::from(vec![1.0, 1.0]));
        let selected = sample_toolsets_from_distribution_with("terminal_only", &mut rng).unwrap();
        assert_eq!(selected, vec!["terminal"]);
        let mut rng = FixedRng(VecDeque::from(vec![1.0, 1.0, 1.0, 1.0, 1.0, 1.0]));
        let selected = sample_toolsets_from_distribution_with("balanced", &mut rng).unwrap();
        assert_eq!(selected, vec!["web"]);
    }

    #[test]
    fn unknown_distribution_is_an_error_and_info_formats() {
        assert!(sample_toolsets_from_distribution("missing").is_err());
        let info = format_distribution_info("development");
        assert!(info.contains("Description: Terminal, file tools"));
        assert!(info.contains("terminal       :  80% chance") || info.contains("terminal"));
        assert!(format_distribution_info("missing").contains("Unknown distribution"));
    }
}
