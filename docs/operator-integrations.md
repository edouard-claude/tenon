# Local integration profiles

The home owner can select exact locally approved revisions through the REST API. Use `tenon plugin approve-revision DIRECTORY` to validate and store a component without staging it. Submit the original manifest to `PUT /v1/plugins/NAME`, then send `{"enabled":true}` or `{"enabled":false}` to `POST /v1/plugins/NAME/activation`. Installation, staging and activation do not grant permission to execute an effect.

Use `tenon mcp connections approve-profile NAME FILE` to authorize a definition on the host. Its printed revision and name identify the profile. Send `{"revision":"<digest>","enabled":true}` to `PUT /v1/mcp/NAME`. The same request with `enabled:false` revokes the connection and its discovered catalog. Local registration also approves the selected definition. Use `tenon mcp connections forget-profile NAME REVISION` to withdraw that approval.

Creation requires `If-None-Match: *`. Replacement and activation require the quoted state ETag from GET in `If-Match`. Every mutation requires an `Idempotency-Key` and cookie-authenticated requests also require `X-CSRF-Token`. ETags cover operator state, including revocation and reactivation. Repeating a key replays its original response and leaves subsequent changes intact.

GET on `/v1/mcp` lists redacted connections for the home owner. MCP protocol POST and DELETE continue to use this endpoint with bearer authentication. Stream GET requests carrying MCP headers or an event-stream Accept header receive HTTP 405.
