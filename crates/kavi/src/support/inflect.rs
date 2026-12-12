//! English inflection for names the framework derives, such as a resource's
//! route parameter (`photos` → `photo`).

/// Words whose singular and plural are the same.
const UNCOUNTABLE: &[&str] = &[
    "audio",
    "data",
    "deer",
    "equipment",
    "feedback",
    "fish",
    "information",
    "metadata",
    "money",
    "news",
    "police",
    "rice",
    "series",
    "sheep",
    "species",
    "staff",
];

/// Plurals that no suffix rule covers, with their singulars.
const IRREGULAR: &[(&str, &str)] = &[
    ("aliases", "alias"),
    ("analyses", "analysis"),
    ("axes", "axis"),
    ("bases", "basis"),
    ("buses", "bus"),
    ("campuses", "campus"),
    ("children", "child"),
    ("cookies", "cookie"),
    ("crises", "crisis"),
    ("criteria", "criterion"),
    ("diagnoses", "diagnosis"),
    ("feet", "foot"),
    ("geese", "goose"),
    ("indices", "index"),
    ("leaves", "leaf"),
    ("lives", "life"),
    ("knives", "knife"),
    ("matrices", "matrix"),
    ("men", "man"),
    ("mice", "mouse"),
    ("movies", "movie"),
    ("oxen", "ox"),
    ("people", "person"),
    ("phenomena", "phenomenon"),
    ("quizzes", "quiz"),
    ("statuses", "status"),
    ("teeth", "tooth"),
    ("theses", "thesis"),
    ("vertices", "vertex"),
    ("viruses", "virus"),
    ("wives", "wife"),
    ("women", "woman"),
];

/// Returns the singular of a plural English noun, keeping any prefix before
/// its last word, so `blog-posts` becomes `blog-post` and `user_addresses`
/// becomes `user_address`.
///
/// Words that are already singular, uncountable, or unknown come back
/// unchanged where the suffix rules allow.
pub(crate) fn singular(value: &str) -> String {
    let start = value
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_alphabetic())
        .map_or(0, |(index, c)| index + c.len_utf8());
    let (stem, word) = value.split_at(start);
    if word.is_empty() {
        return value.to_owned();
    }
    let lower = word.to_ascii_lowercase();
    if UNCOUNTABLE.contains(&lower.as_str()) {
        return value.to_owned();
    }
    if let Some((_, singular)) = IRREGULAR.iter().find(|(plural, _)| *plural == lower) {
        return format!("{stem}{}", match_case(word, singular));
    }
    let (removed, appended) = strip(&lower);
    let mut singular = String::with_capacity(value.len());
    singular.push_str(stem);
    // Suffix rules match ASCII endings, so the cut falls on a character boundary.
    singular.push_str(&word[..word.len() - removed]);
    singular.push_str(appended);
    singular
}

/// How many trailing bytes a suffix rule removes, and what it appends.
fn strip(word: &str) -> (usize, &'static str) {
    const RULES: &[(&str, usize, &str)] = &[
        ("ies", 3, "y"),
        ("sses", 2, ""),
        ("shes", 2, ""),
        ("ches", 2, ""),
        ("xes", 2, ""),
        ("zzes", 2, ""),
        ("ss", 0, ""),
        ("us", 0, ""),
        ("is", 0, ""),
        ("s", 1, ""),
    ];
    RULES
        .iter()
        .find(|(suffix, removed, _)| word.ends_with(suffix) && word.len() > *removed)
        .map_or((0, ""), |&(_, removed, appended)| (removed, appended))
}

/// Spells `singular` in the letter case of `word`: all capitals, a leading
/// capital, or lowercase.
fn match_case(word: &str, singular: &str) -> String {
    if word.chars().all(char::is_uppercase) {
        singular.to_ascii_uppercase()
    } else if word.starts_with(char::is_uppercase) {
        let mut chars = singular.chars();
        chars
            .next()
            .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
            .unwrap_or_default()
    } else {
        singular.to_owned()
    }
}
