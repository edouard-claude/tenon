use crate::Locale;

impl Locale {
    /// Display a run state while preserving unknown wire values for inspection.
    pub fn run_state(self, state: &str) -> &str {
        match state {
            "queued" => self.text("Queued", "En file"),
            "running" => self.text("Running", "En cours"),
            "awaiting_approval" => self.text("Awaiting approval", "En attente d’approbation"),
            "verifying" => self.text("Verifying", "Vérification"),
            "cancelling" => self.text("Cancelling", "Annulation"),
            "interrupted" => self.text("Interrupted", "Interrompu"),
            "blocked_unknown" => self.text("Needs reconciliation", "À réconcilier"),
            "cancelled" => self.text("Cancelled", "Annulé"),
            "succeeded" => self.text("Completed", "Terminé"),
            "failed" => self.text("Failed", "Échec"),
            other => other,
        }
    }
}
