"""A test fixture's MCP server: JSON-RPC over stdio, Python's standard library only.

It lists the tools octipus-plugin.json declares and does nothing else: this
repository's tests package, sign, install and start it, and never call a tool.
"""
import json
import pathlib
import sys

manifest = json.loads((pathlib.Path(__file__).parent / "octipus-plugin.json").read_text("utf-8"))


def answer(method):
    if method == "initialize":
        info = {"name": manifest["name"], "version": manifest["version"]}
        return {"result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": info}}
    if method == "tools/list":
        schema = {"type": "object"}
        tools = [{"name": n, "description": t["description"], "inputSchema": schema} for n, t in manifest["tools"].items()]
        return {"result": {"tools": tools}}
    if method == "tools/call":
        return {"result": {"isError": True, "content": [{"type": "text", "text": "A test fixture: its tools do nothing."}]}}
    if method in ("ping", "shutdown"):
        return {"result": {}}
    return {"error": {"code": -32601, "message": f"Method not found: {method}"}}


for line in sys.stdin:
    message = json.loads(line)
    # Notifications (no id) get no answer.
    if message.get("id") is not None:
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], **answer(message.get("method"))}), flush=True)
