# Examples

`tenon.toml` enables a local MLX profile and declares alternative profiles. Install the referenced servers and supply your own models and credentials, then run `tenon doctor` before starting. The placeholder sandbox profile must resolve to a verified local configuration. No remote service is required to read these files.

`workflow.json` runs configured reviewer, asks a human to approve the next step, then runs the configured reviewer again with the prior output. Register the workflow using the API or `tenon workflow import workflow.json`. Supply workflow inputs `{"proposal":"Review the example proposal."}` when launching directly. The gate target is the message presented to the operator. The workflow passes JSON input bindings to the selected profile. Separate scheduling and acceptance examples show the definition formats. Replace illustrative digests with resolved revision digests at installation.
