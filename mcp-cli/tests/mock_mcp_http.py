#!/usr/bin/env python3
"""Minimal MCP Streamable HTTP server for mcp-cli integration tests.

Responds to JSON-RPC POSTs with plain application/json bodies and a
fixed Mcp-Session-Id, which the Streamable HTTP transport accepts.
"""
import json
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

TOOLS = [
    {
        "name": "http_ping",
        "description": "Return pong over HTTP",
        "inputSchema": {"type": "object", "properties": {}},
    },
]

SESSION = "test-session"


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get("content-length", 0))
        body = self.rfile.read(length)
        try:
            msg = json.loads(body)
        except json.JSONDecodeError:
            self.send_error(400)
            return
        method = msg.get("method")
        mid = msg.get("id")
        if method == "initialize":
            result = {
                "protocolVersion": msg.get("params", {}).get("protocolVersion", "2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-http-mcp", "version": "1.0.0"},
            }
            payload = json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("mcp-session-id", SESSION)
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        elif mid is None:
            # notification: acknowledge
            self.send_response(202)
            self.send_header("content-length", "0")
            self.end_headers()
        elif method == "tools/list":
            payload = json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}}).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("mcp-session-id", SESSION)
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        elif method == "tools/call":
            name = msg.get("params", {}).get("name")
            text = "pong" if name == "http_ping" else f"unknown tool {name}"
            payload = json.dumps({
                "jsonrpc": "2.0", "id": mid,
                "result": {"content": [{"type": "text", "text": text}], "isError": name != "http_ping"},
            }).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("mcp-session-id", SESSION)
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        else:
            payload = json.dumps({
                "jsonrpc": "2.0", "id": mid,
                "error": {"code": -32601, "message": f"method not found: {method}"},
            }).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    port = int(sys.argv[1])
    HTTPServer(("127.0.0.1", port), Handler).serve_forever()
