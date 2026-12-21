#!/usr/bin/env python3
"""A stand-in for a Chromium-family browser, for testing the page tools without one.

It speaks just enough of the DevTools protocol over the pipes a browser started with --remote-debugging-pipe uses:
commands arrive on file descriptor 3 and answers and events leave on file descriptor 4, each a JSON object followed
by a NUL byte. It writes its arguments and the id of a helper process it starts (as a real browser starts helpers) to
notes.json beside itself, so a test can check how it was started and that everything was stopped. Every method it
is sent is added to calls.txt beside it, one line each with the session.

A page whose file is named leave.html moves itself, as a script could, to a file outside any project
(file:///etc/hostname) as it loads.
"""

import base64
import json
import os
import subprocess
import sys

# A one-pixel PNG.
PIXEL = base64.b64encode(
    bytes.fromhex(
        "89504e470d0a1a0a0000000d4948445200000001000000010806000000"
        "1f15c4890000000d49444154789c6360000002000154a24f5d0000000049454e44ae426082"
    )
).decode()

ITEMS = {
    "truncated": False,
    "items": [
        {"t": "line", "p": "# ", "s": "Fake page"},
        {"t": "el", "p": "", "role": "button", "name": "Save"},
        {"t": "el", "p": "", "role": "textbox", "name": "Email", "value": ""},
    ],
}

helper = subprocess.Popen(["sleep", "300"])
notes_path = os.path.join(os.path.dirname(os.path.abspath(sys.argv[0])), "notes.json")
with open(notes_path + ".part", "w") as f:
    json.dump({"args": sys.argv[1:], "helper": helper.pid, "pid": os.getpid()}, f)
os.rename(notes_path + ".part", notes_path)

calls_path = os.path.join(os.path.dirname(os.path.abspath(sys.argv[0])), "calls.txt")
# The address each tab (by session) shows, for Page.getFrameTree.
showing = {}

inp = os.fdopen(3, "rb", buffering=0)
out = os.fdopen(4, "wb", buffering=0)
counter = 0


def send(message):
    out.write(json.dumps(message).encode() + b"\0")


def event(session, method, params):
    send({"method": method, "params": params, "sessionId": session})


def answer(message):
    global counter
    method = message.get("method", "")
    params = message.get("params", {})
    session = message.get("sessionId")
    result = {}
    after = []
    with open(calls_path, "a") as f:
        f.write("%s %s\n" % (session, method))
    if method == "Browser.getVersion":
        result = {"product": "Fake/1.0"}
    elif method == "Target.createTarget":
        counter += 1
        result = {"targetId": "T%d" % counter}
    elif method == "Target.attachToTarget":
        result = {"sessionId": "S" + params["targetId"][1:]}
    elif method == "Page.navigate":
        url = params["url"]
        result = {"frameId": "F", "loaderId": "L"}
        after.append(("Page.frameStartedLoading", {"frameId": "F"}))
        after.append(("Page.frameNavigated", {"frame": {"id": "F", "url": url}}))
        showing[session] = url
        if url.endswith("/leave.html"):
            after.append(("Page.frameNavigated", {"frame": {"id": "F", "url": "file:///etc/hostname"}}))
            showing[session] = "file:///etc/hostname"
        if "broken" in url:
            after.append(("Runtime.consoleAPICalled", {"type": "error", "args": [{"type": "string", "value": "boom"}]}))
            after.append(("Network.requestWillBeSent", {"requestId": "R1", "type": "Script",
                                                        "request": {"url": "http://localhost/missing.js", "method": "GET"}}))
            after.append(("Network.responseReceived", {"requestId": "R1", "type": "Script",
                                                       "response": {"status": 404, "statusText": "Not Found",
                                                                    "url": "http://localhost/missing.js"}}))
            after.append(("Network.loadingFinished", {"requestId": "R1"}))
        after.append(("Page.loadEventFired", {"timestamp": 1}))
    elif method == "Runtime.evaluate":
        expression = params.get("expression", "")
        if "page-tools.refs" in expression and "items" in expression:
            value = ITEMS
        elif expression == "document.title":
            value = "Fake page"
        elif "charCodeAt" in expression:
            value = "0:0"
        elif "page-tools.refs" in expression:
            value = 2
        else:
            value = None
        result = {"result": {"type": "object", "value": value}}
    elif method == "Page.getFrameTree":
        result = {"frameTree": {"frame": {"id": "F", "url": showing.get(session, "about:blank")}}}
    elif method == "Page.getLayoutMetrics":
        result = {"cssLayoutViewport": {"clientWidth": 1280, "clientHeight": 800}, "cssContentSize": {"height": 2000}}
    elif method == "Page.captureScreenshot":
        result = {"data": PIXEL}
    send({"id": message["id"], "result": result})
    for name, p in after:
        event(session, name, p)
    if method == "Browser.close":
        helper.kill()
        sys.exit(0)


buffer = b""
while True:
    chunk = inp.read(65536)
    if not chunk:
        break
    buffer += chunk
    while b"\0" in buffer:
        raw, buffer = buffer.split(b"\0", 1)
        if raw:
            answer(json.loads(raw))
