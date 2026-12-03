use super::Locale;
use tenon_kernel::workflow::InvalidWorkflow;

impl Locale {
    pub fn workflow_error(self, error: &InvalidWorkflow) -> String {
        use tenon_kernel::workflow::InvalidWorkflow::*;
        match (self, error) {
            (Locale::En, e) => e.to_string(),
            (Locale::Fr, Definition) => {
                "Version, identifiant, révision ou limite de ressources du workflow invalide."
                    .into()
            }
            (Locale::Fr, Node(id)) => {
                format!("Le nœud {id} est invalide ou apparaît plusieurs fois.")
            }
            (Locale::Fr, Edge(from, to)) => {
                format!("Nœud inconnu ou liaison dupliquée de {from} vers {to}.")
            }
            (Locale::Fr, Cycle) => "Le workflow contient un cycle.".into(),
            (Locale::Fr, Binding { node, input }) => format!(
                "L’entrée {input} du nœud {node} doit sélectionner une sortie d’un prédécesseur avec un pointeur JSON valide."
            ),
        }
    }
}
