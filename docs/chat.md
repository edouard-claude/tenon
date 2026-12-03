# Local text chat

Configure the model endpoint and agent instructions in a TOML file. The sample
profile `reviewer` uses the `local` MLX model. Set its model ID to a model
served by the configured MLX endpoint. Run one turn with the local CLI.

```sh
tenon --config tenon.toml chat --agent reviewer "Review this proposal"
tenon --config tenon.toml sessions list
tenon --config tenon.toml sessions show SESSION_ID
tenon --config tenon.toml chat --agent reviewer --session SESSION_ID "Summarize your review"
```

Plain output streams text and writes the session and run IDs to stderr.
Add `--json` to receive one finalized response with both IDs, the finish
reason and provider-reported token counts if available.

For OpenRouter, explicitly select an agent whose model profile has
`kind = "openrouter"`. Supply its bearer through the environment variable
formed from `TENON_SECRET_` plus the uppercased secret reference. The example
reference `openrouter_key` resolves to `TENON_SECRET_OPENROUTER_KEY`.

Text turns reserve a single inference effect and send an empty tool set.
The local owner holds the runtime home lock throughout the turn. Session
history is bounded to 256 turns and 4 MiB. The runtime reserves input tokens
conservatively from the serialized message size and framing, then gives the
remaining profile budget to the provider as its output ceiling.

A truncated stream or ambiguous outcome leaves the run quarantined and
returns exit code 5. Inspect it with `tenon inspect RUN_ID` and
`tenon replay RUN_ID` using the same home. Local HTTP fixtures verify the
protocol path and recovery. The live compatibility matrix is tracked by G4.

## Fork and export

```sh
tenon --config tenon.toml fork SOURCE_SESSION --source-run RUN_ID --source-seq 2
tenon --config tenon.toml sessions export SESSION_ID
```

The fork records the source session, run and inclusive durable sequence. Zero
selects the prefix before the first event of that run. The returned checkpoint
is the last visible checkpoint digest or JSON null. Continue the returned
session with `chat --session SESSION_ID`. Its first turn receives only the
messages visible at the boundary, including an unanswered user message.

The versioned JSON export includes the visible user and assistant text, run IDs,
origin sessions, states, sequence bounds and the fork's lineage. Text a user
submitted remains part of their transcript. Provider credentials, host settings,
local file locations, tool or approval records are outside the export format.

For text chat the runtime reserves a conservative token bound from serialized
UTF-8 bytes plus message framing. History compaction starts at 80% of the
profile's effective input budget. It retains recent complete turns and
summarizes the older prefix using bounded attributed excerpts. The admission
pins a versioned summary artifact with the covered range, source sessions,
run sequences and original content digests. Session export and fork continue
to use the original transcript. If the current input and compacted history
cannot fit, the command fails before provider dispatch.
