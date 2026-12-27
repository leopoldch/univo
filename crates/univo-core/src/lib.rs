//! Core types and matching logic for Univo.
//!
//! This crate has no dependency on Python, on network clients or on an
//! inference runtime. Bindings and the engine build on top of it.

mod acronym;
mod budget;
mod compact;
mod compare;
mod distinct;
mod edits;
mod error;
mod exact;
mod fingerprint;
mod lexical;
mod normalize;
mod path;
mod prepare;
mod profile;
mod records;
mod repeated;
mod schema;
mod semantic;
pub mod snapshot;
mod value;
mod weights;
mod within;

pub use acronym::{
    ACRONYM_SIMILARITY, AcronymKeys, MAX_ACRONYM_CHARS, MIN_ACRONYM_CHARS, acronym,
    acronym_similarity, initials,
};
pub use compact::{CompactQuery, CompactTexts};
pub use compare::{
    Comparison, FieldComparison, SCORING_VERSION, Score, Signal, compare, compare_with_vectors,
    field_similarity, has_value, lexical_similarity, score_with_vectors, similarities_with_vectors,
    similarity_at,
};
pub use distinct::{DISTINCT_WORDS_FACTOR, distinct_words};
pub use edits::{EditPattern, central, full_edit_similarity};
pub use error::{Detail, Error, ErrorCode, ErrorKind, RecordLocation, Result};
pub use exact::{
    ExactMatch, exact_fingerprint, exact_match, has_exact_evidence, is_exact_match,
    partition_fingerprint, value_fingerprint,
};
pub use lexical::{
    MAX_EDIT_CHARS, ShortText, Trigrams, edit_similarity, jaccard, positional_trigrams,
    trigram_codes,
};
pub use normalize::{
    InvalidHostname, KeyCollision, NORMALIZER_VERSION, NormalizedValue, Transforms,
    normalize_hostname, normalize_text, normalize_value,
};
pub use path::FieldPath;
pub use prepare::{FieldState, PreparedField, PreparedRecord, RecordId, prepare, prepare_repeated};
pub use profile::{ColumnUse, Profile, Seen, SuggestedColumn};
pub use records::{Column, FieldView, Joined, RecordView, Records, StateView, ValueView};
pub use repeated::{Part, RepeatedTexts};
pub use schema::{
    Conflict, Exact, ExactNormalizer, Field, FieldKind, Limits, MAX_NESTING_DEPTH, Schema,
    SchemaBuilder, Text, TextMode,
};
pub use semantic::{
    SKETCH_GROUP, SketchGroup, dot, dots, dots_reaching, rest_norm, rounding_margin,
    semantic_similarity,
};
pub use value::{DuplicateKey, Finite, Lookup, Map, Value};
pub use weights::{
    CLOSE_SIMILARITY, FieldWeights, Fit, LEVELS, Level, PARTIAL_SIMILARITY, Weights,
};
pub use within::{WordSequence, held_words, word_runs, word_sequence};

/// Version of the Univo core, shared by every binding.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
