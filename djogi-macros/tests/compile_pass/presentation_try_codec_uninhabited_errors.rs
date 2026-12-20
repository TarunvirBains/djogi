//! A fallible presentation codec whose error type is uninhabited
//! (`Infallible`, or an empty enum) generates no unreachable code: the
//! in-memory conversion and the visage row decoder map codec errors through
//! a library function rather than a generated closure over the error.
#![deny(unreachable_code)]

use std::convert::Infallible;

use djogi::prelude::*;
use djogi::presentation::{PresentationCodecInfo, Queryability, Reversibility, TryPresentationCodec};

pub struct NeverFails;

impl PresentationCodecInfo<String> for NeverFails {
    type Output = String;
    const REVERSIBILITY: Reversibility = Reversibility::OneWay;
    const QUERYABILITY: Queryability = Queryability::Disabled;
}

impl TryPresentationCodec<String> for NeverFails {
    type Error = Infallible;

    fn try_present(value: &String) -> Result<String, Self::Error> {
        Ok(value.to_uppercase())
    }
}

#[derive(Debug)]
pub enum NoError {}

impl std::fmt::Display for NoError {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {}
    }
}

impl std::error::Error for NoError {}

pub struct AlsoNeverFails;

impl PresentationCodecInfo<String> for AlsoNeverFails {
    type Output = usize;
    const REVERSIBILITY: Reversibility = Reversibility::OneWay;
    const QUERYABILITY: Queryability = Queryability::Disabled;
}

impl TryPresentationCodec<String> for AlsoNeverFails {
    type Error = NoError;

    fn try_present(value: &String) -> Result<usize, Self::Error> {
        Ok(value.len())
    }
}

#[model(table = "uninhabited_codec_errors")]
#[derive(Debug, Clone)]
pub struct Profile {
    #[field(
        expose(public),
        protected(
            sensitivity = "pii",
            rationale = "presentation codec with an infallible error type",
            per_scope = { public = { try_presentation_codec = NeverFails } }
        )
    )]
    pub nickname: String,
    #[field(
        expose(public),
        protected(
            sensitivity = "pii",
            rationale = "presentation codec with an empty-enum error type",
            per_scope = { public = { try_presentation_codec = AlsoNeverFails } }
        )
    )]
    pub handle: String,
}

fn main() {
    fn converts(profile: &Profile) -> Result<ProfilePublic, VisageError> {
        ProfilePublic::try_from(profile)
    }
    let _ = converts;
    let _ = ProfilePublic::limit(1);
}
