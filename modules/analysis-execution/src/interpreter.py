"""Trusted, attempt-local cells. Protocol messages use the original streams."""
import contextlib
import json
import sys
import traceback

decoder = {}
exec(sys.argv[1], decoder)
limit = int(sys.argv[2])


def send(message):
    print(json.dumps(message, ensure_ascii=False), file=sys.__stdout__, flush=True)


def sql(statement):
    send({"sql": statement})
    reply = json.loads(sys.__stdin__.readline())
    if "error" in reply:
        raise RuntimeError(reply["error"])
    result = reply["result"]
    result["rows"] = [
        {key: decoder["decode_cell"](cell) for key, cell in row.items()}
        for row in result["rows"]
    ]
    return result


class Capture:
    def __init__(self):
        self.data = bytearray()
        self.truncated = False

    def write(self, text):
        data = text.encode("utf-8")
        remaining = limit - len(self.data)
        self.data.extend(data[:remaining])
        self.truncated |= len(data) > remaining
        return len(text)

    def flush(self):
        pass


namespace = {"sql": sql, "__name__": "__main__"}
for line in sys.__stdin__:
    output = Capture()
    with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
        try:
            exec(compile(json.loads(line)["code"], "<cell>", "exec"), namespace)
            status = "succeeded"
        except Exception:
            traceback.print_exc()
            status = "failed"
    send({"result": {"status": status, "output": output.data.decode("utf-8", "replace"),
                     "truncated": output.truncated}})
