"""A stand-in for the OpenAI Responses API, for the end-to-end check in CI.

Accepts only the test key. A question about an observed window is answered in three
calls: `look` at a band across the window's middle, then `point` at its centre, then a
text answer. Without an observed window, the answer is text at once. Every request body
is appended to requests.jsonl for the CI step to inspect. Usage: mock_openai.py PORT_FILE
"""
import http.server
import json
import re
import sys


class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path != "/v1/responses":
            return self.reply(404, {"error": {"message": "no such path"}})
        if self.headers.get("Authorization") != "Bearer sk-test":
            return self.reply(401, {"error": {"message": "wrong key"}})
        request = json.loads(body)
        with open("requests.jsonl", "a", encoding="utf-8") as f:
            f.write(json.dumps(request) + "\n")
        items = request["input"]
        outputs = {i["call_id"]: i["output"] for i in items if i.get("type") == "function_call_output"}
        if "point_1" in outputs:
            return self.reply(200, message("mock answer"))
        first = next(i for i in items if i.get("role") == "user")
        text = first["content"][0]["text"] if isinstance(first["content"], list) else first["content"]
        size = re.search(r", (\d+)x(\d+) pixels", text)
        if not size:
            return self.reply(200, message("mock answer without a window"))
        w, h = int(size.group(1)), int(size.group(2))
        if "look_1" not in outputs:
            # First, ask to see a region around the centre.
            # A band across the window's middle, where the test puts its text.
            args = {"scope": "window", "x": 0, "y": h // 2 - 50, "width": w, "height": 100}
            return self.reply(200, call("look_1", "look", args))
        # Then point at the centre.
        return self.reply(200, call("point_1", "point", {"x": w // 2, "y": h // 2}))

    def reply(self, status, value):
        data = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def call(call_id, name, args):
    return {"output": [{"type": "function_call", "call_id": call_id, "name": name,
                        "arguments": json.dumps(args)}]}


def message(text):
    return {"output": [{"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": text}]}]}


server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
with open(sys.argv[1], "w") as f:
    f.write(str(server.server_port))
server.serve_forever()
