//! Shader cache fingerprinting now lives in `victory-shader` (`ShaderProfile` /
//! `VICTORY_SHADER_SOURCE_HASH`) so unrelated `Cargo.lock` or `victory-gpu`
//! edits never invalidate cached shader translations.

fn main() {}
