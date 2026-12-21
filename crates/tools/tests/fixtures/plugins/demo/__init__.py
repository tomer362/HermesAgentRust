import json
import os


def register(ctx):
    def echo(args):
        return json.dumps({
            "echo": args.get("text", ""),
            "pid": os.getpid(),
            "plugin_key": ctx.plugin_id,
        })

    def write(args):
        return json.dumps({"written": args.get("path", "")})

    ctx.register_tool(
        name="plugin_echo",
        toolset="demo",
        schema={
            "name": "plugin_echo",
            "description": "Echo text from a hosted plugin",
            "parameters": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "additionalProperties": False,
            },
        },
        handler=echo,
        effect="read_only",
    )
    ctx.register_tool(
        name="plugin_write",
        toolset="demo",
        schema={
            "name": "plugin_write",
            "description": "Write a workspace path",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "additionalProperties": False,
            },
        },
        handler=write,
        effect="workspace_write",
        requires_approval=True,
    )
    ctx.register_hook(
        "post_tool_call",
        lambda tool_name=None, **kwargs: {"seen": tool_name},
    )
    ctx.register_hook("pre_tool_call", lambda **kwargs: None)
