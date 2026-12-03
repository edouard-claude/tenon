// A deterministic Responses peer for the isolated Codex app-server compatibility test.
package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strings"
	"time"
)

func main() {
	http.HandleFunc("/v1/responses", func(w http.ResponseWriter, r *http.Request) {
		if r.Method != "POST" {
			http.Error(w, "method", 405)
			return
		}
		b, err := io.ReadAll(http.MaxBytesReader(w, r.Body, 2<<20))
		if err != nil {
			http.Error(w, "limit", 413)
			return
		}
		var req map[string]any
		if json.Unmarshal(b, &req) != nil || req["model"] != "fixture-model" || !strings.Contains(string(b), "fixture prompt") {
			http.Error(w, "input", 400)
			return
		}
		time.Sleep(3 * time.Second)
		w.Header().Set("Content-Type", "text/event-stream")
		seq := 0
		emit := func(event string, data map[string]any) {
			data["type"] = event
			data["sequence_number"] = seq
			seq++
			raw, _ := json.Marshal(data)
			fmt.Fprintf(w, "event: %s\ndata: %s\n\n", event, raw)
			w.(http.Flusher).Flush()
		}
		item := map[string]any{"type": "message", "id": "m1", "role": "assistant", "status": "in_progress", "content": []any{}}
		resp := map[string]any{"id": "resp_1", "object": "response", "created_at": 1, "model": "fixture-model", "status": "in_progress", "output": []any{}}
		emit("response.created", map[string]any{"response": resp})
		emit("response.output_item.added", map[string]any{"output_index": 0, "item": item})
		part := map[string]any{"type": "output_text", "text": "", "annotations": []any{}}
		emit("response.content_part.added", map[string]any{"item_id": "m1", "output_index": 0, "content_index": 0, "part": part})
		emit("response.output_text.delta", map[string]any{"item_id": "m1", "output_index": 0, "content_index": 0, "delta": "isolated fixture answer"})
		part["text"] = "isolated fixture answer"
		emit("response.output_text.done", map[string]any{"item_id": "m1", "output_index": 0, "content_index": 0, "text": part["text"]})
		item["content"] = []any{part}
		item["status"] = "completed"
		emit("response.output_item.done", map[string]any{"output_index": 0, "item": item})
		resp["output"] = []any{item}
		resp["status"] = "completed"
		resp["usage"] = map[string]int{"input_tokens": 2, "output_tokens": 3, "total_tokens": 5}
		emit("response.completed", map[string]any{"response": resp})
	})
	if err := http.ListenAndServe("127.0.0.1:8199", nil); err != nil {
		panic(err)
	}
}
