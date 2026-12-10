import asyncio
from collections.abc import Iterable
from datetime import datetime, timezone

from langgraph.store.base import (
    BaseStore, GetOp, Item, ListNamespacesOp, Op, PutOp, Result, SearchItem, SearchOp,
)

from .client import MemoryClient


def _item(value, *, search=False):
    if value is None:
        return None
    fields = dict(
        namespace=tuple(value["namespace"]), key=value["key"], value=value["value"],
        created_at=datetime.fromtimestamp(value["created_at"] / 1000, timezone.utc),
        updated_at=datetime.fromtimestamp(value["updated_at"] / 1000, timezone.utc),
    )
    return SearchItem(**fields, score=value.get("score")) if search else Item(**fields)


class MoonshotStore(BaseStore):
    """LangGraph store using in-process Moonshot memory by directory.

    Explicit command/address options select an optional external backend.
    Query searches are lexical, not embedding similarity. Batches preserve input
    order but are not transactions. TTL is deliberately unsupported.
    """

    supports_ttl = False

    def __init__(self, *, directory=None, command=None, address=None, timeout=30):
        self.client = MemoryClient(
            directory=directory, command=command, address=address, timeout=timeout,
        )

    def batch(self, ops: Iterable[Op]) -> list[Result]:
        results = []
        for op in ops:
            if isinstance(op, GetOp):
                value = self.client.request({"op": "get", "namespace": op.namespace, "key": op.key})
                results.append(_item(value))
            elif isinstance(op, PutOp):
                if op.ttl is not None:
                    raise NotImplementedError("MoonshotStore does not support TTL")
                request = {"namespace": op.namespace, "key": op.key}
                if op.value is None:
                    request["op"] = "delete"
                else:
                    request.update(op="put", value=op.value, index=op.index)
                self.client.request(request)
                results.append(None)
            elif isinstance(op, SearchOp):
                values = self.client.request({
                    "op": "search", "namespace": op.namespace_prefix,
                    "query": op.query, "filter": op.filter,
                    "limit": op.limit, "offset": op.offset,
                })
                results.append([_item(value, search=True) for value in values])
            elif isinstance(op, ListNamespacesOp):
                values = self.client.request({"op": "list_namespaces", "limit": 2**31 - 1})
                found = set()
                for namespace in values:
                    matched = True
                    for condition in op.match_conditions or ():
                        path = condition.path
                        if len(path) > len(namespace):
                            matched = False
                            break
                        actual = namespace[:len(path)] if condition.match_type == "prefix" else namespace[len(namespace) - len(path):] if path else []
                        if not all(p == "*" or p == v for p, v in zip(path, actual)):
                            matched = False
                            break
                    if matched:
                        found.add(tuple(namespace[:op.max_depth] if op.max_depth is not None else namespace))
                results.append(sorted(found)[op.offset:op.offset + op.limit])
            else:
                raise TypeError(f"unsupported LangGraph operation: {type(op).__name__}")
        return results

    async def abatch(self, ops: Iterable[Op]) -> list[Result]:
        return await asyncio.to_thread(self.batch, list(ops))

    def close(self):
        self.client.close()

    def read_document(self, locator):
        return self.client.read_document(locator)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()
