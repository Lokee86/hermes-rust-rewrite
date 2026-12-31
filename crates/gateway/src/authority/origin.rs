use super::*;

impl AdmissionOrigin<'_> {
    pub(super) fn client_turn(&self) -> Option<ClientTurn> {
        match self {
            Self::Chat { client_turn, .. } => client_turn.clone(),
            _ => None,
        }
    }

    /// A local-native desktop client captures draft blobs itself and
    /// submits full objects without gateway staging, so the staged
    /// digest fence does not apply to its Chat admissions; admission
    /// still integrity-checks those blobs (`validate_snapshot`), and
    /// the generation>1 exact-match fence below still applies. Every
    /// other Chat admission (remote canonical, HTTP login) and every
    /// Member admission remains fenced.
    pub(super) fn local_native(&self) -> bool {
        matches!(self, Self::Chat { local_native: true, .. })
    }
}
