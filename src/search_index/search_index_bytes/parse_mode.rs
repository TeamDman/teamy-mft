/// Choose complete structural checking or the trusted query path for our own published bytes.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum ParseMode {
    Validated,
    Trusted,
}

impl ParseMode {
    pub(super) fn should_validate(self) -> bool {
        matches!(self, Self::Validated)
    }
}
