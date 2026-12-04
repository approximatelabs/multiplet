//! Agent names for an agent group's `naming`.
//!
//! `ids` (the default) numbers agents `<group>-0000`, `<group>-0001`, ...; the other styles
//! give names. Names are deterministic: the same group name and naming always give the same
//! names in the same order (growing a group keeps its first names), so a fleet file means the
//! same agents every time. Names are unique within a fleet; when a pool runs out, names repeat
//! with a `-2`, `-3` ... suffix. Every name is a valid id: lowercase ASCII letters, digits and
//! hyphens, starting with a letter.
//!
//! Living people are left out of `famous-names` on purpose; a custom list can name agents
//! anything.
use crate::errors::{spec, Result};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Style { Ids, Common, Famous, Readable, Hex, Any }

const STYLES: [Style; 6] = [Style::Ids, Style::Common, Style::Famous, Style::Readable, Style::Hex, Style::Any];

impl Style {
    fn name(self) -> &'static str {
        match self {
            Self::Ids => "ids", Self::Common => "common-names", Self::Famous => "famous-names",
            Self::Readable => "random-readable", Self::Hex => "random-hex", Self::Any => "random-any",
        }
    }
}

pub(crate) fn styles() -> String { STYLES.map(Style::name).join(", ") }

// Ordinary given names from many cultures; no two are a single edit apart.
pub const COMMON: &[&str] = &[
    "james", "john", "mary", "linda", "michael", "sarah", "david", "emma", "joe", "phillip",
    "grace", "henry", "alice", "oliver", "lucy", "jack", "rose", "ben", "kate", "tom", "walter",
    "ruth", "frank", "helen", "george", "clara", "arthur", "edith", "peter", "nora", "simon",
    "mateo", "sofia", "lucia", "diego", "carmen", "javier", "pablo", "elena", "marco", "luis",
    "ines", "camila", "andres", "valeria", "gabriel", "joao", "tiago", "beatriz", "rafael",
    "leticia", "chloe", "pierre", "margot", "hugo", "celine", "jonas", "felix", "greta", "lukas",
    "giulia", "chiara", "francesca", "sven", "ingrid", "lars", "astrid", "freya", "bjorn", "nils",
    "sigrid", "ivan", "olga", "dmitri", "katya", "pavel", "milena", "tomasz", "nikos", "yannis",
    "emre", "elif", "mehmet", "zeynep", "omar", "layla", "yusuf", "amira", "karim", "nour",
    "hassan", "fatima", "samir", "dariush", "shirin", "arash", "eitan", "yael", "arjun", "priya",
    "rohan", "ananya", "vikram", "aditya", "meera", "rahul", "neha", "wei", "jun", "hao", "xin",
    "yan", "ming", "yuki", "haruto", "sakura", "kenji", "aiko", "daichi", "riku", "minjun", "jiwoo",
    "seojun", "hyun", "soyeon", "thu", "somchai", "malee", "kofi", "ama", "kwame", "chidi", "ngozi",
    "tunde", "zola", "thabo", "amani", "wanjiru", "juma", "baraka", "aisha", "kai", "aroha", "tane",
    "tamar", "giorgio", "wiktor", "heidi", "despina", "etienne", "deepa", "folake", "ifeoma",
    "thandiwe",
];
// Famous figures, historical, by the name they are known by.
pub const FAMOUS: &[&str] = &[
    "einstein", "newton", "curie", "darwin", "turing", "lovelace", "hopper", "noether", "tesla",
    "feynman", "bohr", "planck", "kepler", "galileo", "copernicus", "faraday", "maxwell", "pasteur",
    "mendel", "hawking", "sagan", "franklin", "meitner", "ramanujan", "gauss", "euler", "riemann",
    "hilbert", "godel", "shannon", "neumann", "dijkstra", "babbage", "boole", "lamarr", "fermi",
    "dirac", "heisenberg", "schrodinger", "pauli", "hubble", "herschel", "nightingale",
    "mcclintock", "carson", "hypatia", "khwarizmi", "archimedes", "euclid", "pythagoras",
    "aristotle", "plato", "socrates", "confucius", "laozi", "leonardo", "michelangelo", "picasso",
    "vangogh", "monet", "rembrandt", "kahlo", "okeeffe", "matisse", "bach", "mozart", "beethoven",
    "chopin", "vivaldi", "ellington", "armstrong", "coltrane", "fitzgerald", "simone", "bowie",
    "hendrix", "shakespeare", "austen", "tolstoy", "dickens", "twain", "orwell", "woolf", "borges",
    "marquez", "morrison", "angelou", "tagore", "rumi", "homer", "dante", "cervantes", "kafka",
    "hemingway", "monroe", "hepburn", "chaplin", "kurosawa", "hitchcock", "earhart", "gagarin",
    "tereshkova", "amundsen", "shackleton", "cousteau", "edison", "watt", "hamming", "ritchie",
    "kernighan", "mccarthy", "minsky", "lamport", "hamilton", "johnson", "goodall", "humboldt",
    "linnaeus", "avogadro", "lavoisier", "volta", "ampere", "ohm", "fourier", "laplace", "lagrange",
    "pascal", "fibonacci", "leibniz", "descartes", "spinoza", "kant", "hume",
];
pub const ADJECTIVES: &[&str] = &[
    "calm", "bright", "quiet", "swift", "amber", "brave", "clever", "crisp", "dusty", "eager",
    "fuzzy", "gentle", "golden", "happy", "hidden", "icy", "jolly", "keen", "lucky", "mellow",
    "misty", "nimble", "plucky", "proud", "rapid", "rusty", "shiny", "silent", "silver", "sleepy",
    "slippery", "sly", "snowy", "solar", "spicy", "steady", "stormy", "sunny", "tidy", "tiny",
    "vivid", "wild", "windy", "witty", "bold", "cosmic", "curly", "daring", "dizzy", "fancy",
    "fierce", "frosty", "glad", "grand", "humble", "lively", "lunar", "merry", "noble", "polite",
    "quick", "quirky", "royal", "sandy", "sharp", "smooth", "soft", "spry", "stellar", "sturdy",
    "sweet", "upbeat", "velvet", "wary", "wise", "woolly",
];
pub const NOUNS: &[&str] = &[
    "walnut", "harbor", "falcon", "pebble", "comet", "maple", "otter", "lantern", "meadow", "river",
    "cedar", "ember", "fox", "gecko", "heron", "iris", "jasper", "kettle", "lemon", "lynx",
    "marble", "nectar", "orchid", "panda", "quartz", "raven", "saffron", "thistle", "tulip",
    "violet", "willow", "zephyr", "acorn", "badger", "canyon", "dune", "finch", "glacier", "hazel",
    "island", "juniper", "kiwi", "lagoon", "mango", "nebula", "olive", "pepper", "quill", "reef",
    "sparrow", "tiger", "urchin", "valley", "walrus", "beacon", "biscuit", "cobalt", "delta",
    "forest", "garnet", "harvest", "jigsaw", "koala", "ladder", "mosaic", "nugget", "oasis",
    "puffin", "radish", "summit", "teapot", "turnip", "vortex", "wombat", "yarrow",
];

fn key(seed: &str, item: &str) -> [u8; 32] {
    Sha256::digest(format!("{seed}\0{item}").as_bytes()).into()
}

fn ordered(pool: impl IntoIterator<Item = String>, seed: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out: Vec<String> = pool.into_iter().filter(|v| seen.insert(v.clone())).collect();
    out.sort_by_cached_key(|v| key(seed, v));
    out
}

enum Pool {
    Words(Vec<String>, usize),
    Hex(usize, VecDeque<String>),
}

impl Pool {
    fn next(&mut self, seed: &str) -> String {
        match self {
            Self::Words(v, k) => {
                let name = &v[*k % v.len()];
                let out = if *k < v.len() { name.clone() } else { format!("{name}-{}", *k / v.len() + 1) };
                *k += 1;
                out
            }
            Self::Hex(i, q) => loop {
                if let Some(v) = q.pop_front() {
                    return v;
                }
                let h = format!("{:x}", Sha256::digest(format!("{seed}\0hex\0{i}")));
                *i += 1;
                for k in (0..h.len() - 6).step_by(6) {
                    if matches!(h.as_bytes()[k], b'a'..=b'f') {
                        q.push_back(h[k..k + 6].into())
                    }
                }
            },
        }
    }
}

pub(crate) enum Naming {
    Style(Style),
    List(Vec<String>),
}

impl Naming {
    pub(crate) fn style(text: &str) -> Option<Self> {
        STYLES.into_iter().find(|s| s.name() == text).map(Self::Style)
    }

    /// Assign unique names and reserve them in the fleet.
    pub(crate) fn assign(self, group: &str, count: usize, taken: &mut HashSet<String>) -> Result<Vec<String>> {
        if matches!(self, Self::Style(Style::Ids)) {
            let out: Vec<_> = (0..count).map(|k| format!("{group}-{k:04}")).collect();
            taken.extend(out.iter().cloned());
            return Ok(out);
        }
        let strings = |pool: &[&str]| pool.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let (seed, mut pools) = match self {
            Self::List(words) => {
                let seed = format!("{group}\0{}", words.join(","));
                (seed, vec![Pool::Words(ordered_unique(words), 0)])
            }
            Self::Style(style) => {
                let seed = format!("{group}\0{}", style.name());
                let mut pools = Vec::new();
                if matches!(style, Style::Common | Style::Any) {
                    pools.push(Pool::Words(ordered(strings(COMMON), &seed), 0));
                }
                if matches!(style, Style::Famous | Style::Any) {
                    pools.push(Pool::Words(ordered(strings(FAMOUS), &seed), 0));
                }
                if matches!(style, Style::Hex | Style::Any) {
                    pools.push(Pool::Hex(0, VecDeque::new()));
                }
                if matches!(style, Style::Readable | Style::Any) {
                    let words = ADJECTIVES.iter().flat_map(|a| NOUNS.iter().map(move |n| format!("{a}{n}")));
                    pools.push(Pool::Words(ordered(words, &seed), 0));
                }
                (seed, pools)
            }
        };
        let mut out = Vec::with_capacity(count);
        for k in 0..count {
            let empty = || spec(format!("agent group {group}: its naming has no names"));
            let draw = key(&seed, &format!("style{k}"));
            let index = u32::from_be_bytes([draw[0], draw[1], draw[2], draw[3]]) as usize % pools.len();
            let pool = &mut pools[index];
            if matches!(pool, Pool::Words(v, _) if v.is_empty()) {
                return Err(empty());
            }
            loop {
                let candidate = pool.next(&seed);
                if taken.insert(candidate.clone()) {
                    out.push(candidate);
                    break;
                }
            }
        }
        Ok(out)
    }
}

/// A custom list keeps its order, without repeats.
fn ordered_unique(words: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    words.into_iter().filter(|n| seen.insert(n.clone())).collect()
}
