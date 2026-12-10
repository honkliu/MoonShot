import argparse
import asyncio
import json
from typing import Any

from mcp.server.fastmcp import FastMCP
from mcp.types import CallToolResult, TextContent

from .client import MemoryClient


def create_server(client: MemoryClient, namespace: tuple[str, ...] = ("memory",)) -> FastMCP:
    if not namespace or any(not isinstance(part, str) or not part for part in namespace):
        raise ValueError("namespace must contain nonempty strings")
    scope = list(namespace)
    server = FastMCP("Moonshot Memory")

    async def request(op: str, **fields: Any) -> Any:
        return await asyncio.to_thread(client.request, {"op": op, "namespace": scope, **fields})

    def result(value: Any) -> CallToolResult:
        return CallToolResult(content=[TextContent(type="text", text=json.dumps(value, ensure_ascii=False))],
                              structuredContent={"result": value})

    @server.tool()
    async def memory_put(key: str, value: dict[str, Any], index: bool | list[str] | None = None) -> CallToolResult:
        """Store durable memory and publish its index. Scope is fixed by the host."""
        return result(await request("put", key=key, value=value, index=index))

    @server.tool()
    async def memory_get(key: str, revision: int | None = None) -> CallToolResult:
        """Read an exact record, optionally at its original revision."""
        return result(await request("get", key=key, **({"revision": revision} if revision is not None else {})))

    @server.tool()
    async def memory_search(query: str | None = None, filter: dict[str, Any] | None = None,
                            limit: int = 10, offset: int = 0) -> CallToolResult:
        """Search indexed memory. Results include packed-document source locators."""
        return result(await request("search", query=query, filter=filter, limit=limit, offset=offset))

    @server.tool()
    async def memory_read(locator: str) -> CallToolResult:
        """Read the original packed document range identified by a search hit."""
        item = await request("read_source", locator=locator)
        if item["namespace"] != scope:
            raise ValueError("source is outside this server's namespace")
        return result(item)

    @server.tool()
    async def memory_history(key: str | None = None, after_revision: int = 0, limit: int = 50) -> CallToolResult:
        """Read original revisions, including deletes. Source evidence is retained."""
        return result(await request("history", after_revision=after_revision, limit=limit,
                                    **({"key": key} if key is not None else {})))

    @server.tool()
    async def memory_delete(key: str) -> CallToolResult:
        """Delete from active retrieval and update the index; retain original evidence."""
        return result(await request("delete", key=key))

    @server.tool()
    async def memory_info() -> CallToolResult:
        """Show Moonshot's owned index and original-record file locations."""
        return result(await request("info"))

    return server


def main() -> None:
    parser = argparse.ArgumentParser(description="Moonshot memory MCP server (stdio)")
    parser.add_argument("directory", help="Moonshot-owned memory/index directory")
    parser.add_argument("--namespace", nargs="+", default=["memory"], help="Host-defined namespace (default: memory)")
    args = parser.parse_args()
    with MemoryClient(directory=args.directory) as client:
        create_server(client, tuple(args.namespace)).run(transport="stdio")


if __name__ == "__main__":
    main()
