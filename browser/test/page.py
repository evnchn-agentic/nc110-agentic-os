#!/usr/bin/env python3
"""Open the built page in real browsers and use it. page.py [chromium|firefox|webkit|phone ...]   Needs playwright."""
import functools, http.server, pathlib, sys, threading, time
from playwright.sync_api import sync_playwright

HERE = pathlib.Path(__file__).resolve().parent.parent
OUT = HERE / "build/page"
OUT.mkdir(exist_ok=True)


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=HERE / "build"))
threading.Thread(target=srv.serve_forever, daemon=True).start()
URL = f"http://127.0.0.1:{srv.server_port}/nc110.html"
# a hash and the number of different colours of what the canvas shows
LOOK = """() => { const d = new Uint32Array(document.querySelector('canvas').getContext('2d').getImageData(0, 0, 1024, 600).data.buffer);
  let h = 0; const s = new Set(); for (const p of d) { h = Math.imul(h ^ p, 16777619); s.add(p); } return [h, s.size]; }"""

# The plasma changes little from one row to the next, except where one frame ends and another begins.
TORN = """() => new Promise((done) => { const c = CanvasRenderingContext2D.prototype, put = c.putImageData, all = [];
  c.putImageData = function (im, ...a) { const d = im.data, rows = [];
    for (let y = 60; y < 600; y++) { let s = 0; for (let x = 0; x < 4096; x += 32) for (let k = 0; k < 3; k++) s += Math.abs(d[y * 4096 + x + k] - d[y * 4096 - 4096 + x + k]); rows.push(s); }
    all.push(Math.max(...rows) / [...rows].sort((a, b) => a - b)[270]); return put.call(this, im, ...a); };
  setTimeout(() => { c.putImageData = put; done([all.filter((r) => r > 4).length, all.length, Math.max(...all)]); }, 4000); })"""


def check(p, kind):
    phone = kind == "phone"
    b = getattr(p, "webkit" if phone else kind).launch()
    try:
        c = b.new_context(**(p.devices["iPhone 13"] if phone else dict(viewport=dict(width=1280, height=860))))
        g, errors = c.new_page(), []
        g.on("pageerror", lambda e: errors.append(str(e)))
        g.on("console", lambda m: m.type == "error" and errors.append(m.text))
        t0 = time.time()
        g.add_init_script("const W = Worker; self.boots = 0; self.Worker = class extends W { constructor(...a) { super(...a); boots++; } }")
        g.goto(URL)
        look = lambda: g.evaluate(LOOK)
        g.evaluate('''() => { const t = setInterval(() => document.querySelector('canvas').dispatchEvent(
          new PointerEvent('pointermove', { clientX: 300 + Math.random() * 50, clientY: 200 })), 5); setTimeout(() => clearInterval(t), 1500); }''')  # from the start

        def until(what, ok, secs=15):
            end = time.time() + secs
            while not ok(look()):
                assert time.time() < end, f"{kind}: {what}: never happened, canvas {look()}, {g.inner_text('#speed')}, {errors}"
                time.sleep(.1)

        press = (lambda code: g.tap(f"[data-code={code}]")) if phone else (lambda code: g.keyboard.press(code))
        until("home screen", lambda s: s[1] > 3)
        boot = time.time() - t0
        time.sleep(1)
        g.screenshot(path=OUT / f"{kind}-home.png", full_page=True)
        assert g.evaluate("document.documentElement.scrollWidth <= innerWidth"), "sideways scrolling"
        press("KeyG")
        until("tunnel", lambda s: s[1] > 60)
        time.sleep(5)
        frames = g.evaluate("""() => new Promise((done) => { const c = CanvasRenderingContext2D.prototype, put = c.putImageData; let n = 0;
          c.putImageData = function (...a) { n++; return put.apply(this, a); }; setTimeout(() => { c.putImageData = put; done(n / 4); }, 4000); })""")
        speed = g.inner_text("#speed")
        g.locator("canvas").screenshot(path=OUT / f"{kind}-tunnel.png")
        press("Space")
        time.sleep(3)
        g.locator("canvas").screenshot(path=OUT / f"{kind}-plasma.png")
        torn = g.evaluate(TORN)
        assert torn[1] > 10, f"{kind}: only {torn[1]} pictures in 4 s"
        assert torn[0] <= torn[1] * .05, f"{kind}: {torn[0]} of {torn[1]} pictures are half one frame, half the next"
        press("Escape")
        until("back home", lambda s: s[1] < 60)
        press("KeyZ")  # the demo switches to its own text size and back: the pointer must follow
        time.sleep(.7)
        press("KeyD")
        time.sleep(1.5)
        before = look()
        x = g.locator("canvas").bounding_box()
        at = lambda col, row: (x["x"] + (col + .5) / 85 * x["width"], x["y"] + (row + .5) / 25 * x["height"])  # a character cell
        lit = """([c, r]) => { const d = document.querySelector('canvas').getContext('2d').getImageData(c * 12, r * 24, 12, 24).data;
          let n = 0; for (let i = 0; i < d.length; i += 4) n += d[i] + d[i + 1] + d[i + 2] > 200; return n; }"""
        path = [(8, 8), (14, 12), (20, 9), (26, 15)]
        if phone:  # one finger, dragged
            for i, (c, r) in enumerate(path):
                g.evaluate("""([x, y, t]) => document.querySelector('canvas').dispatchEvent(new PointerEvent(t, { clientX: x, clientY: y, buttons: 1,
                  pointerType: 'touch', bubbles: true }))""", [*at(c, r), "pointermove" if i else "pointerdown"])
                time.sleep(.2)
        else:
            for c, r in path:
                g.mouse.move(*at(c, r))
                time.sleep(.2)
        time.sleep(.3)
        drawn = [g.evaluate(lit, p) for p in path]
        assert g.evaluate(lit, (10, 15)) == 0, "a cell nobody touched is lit"
        assert all(n > 20 for n in drawn), f"{kind}: the trail is not under the pointer: {drawn}"
        time.sleep(.7)
        g.locator("canvas").screenshot(path=OUT / f"{kind}-demo.png")
        assert look() != before
        press("Escape")
        for _ in range(2):  # three sizes: back to the first
            time.sleep(.7)
            press("KeyZ")
        time.sleep(.7)
        tap = g.touchscreen.tap if phone else g.mouse.click
        tap(*at(6, 17))  # "SSH" in the on-screen menu: there is no network, and the menu must survive that
        time.sleep(1)
        g.locator("canvas").screenshot(path=OUT / f"{kind}-ssh.png")
        tap(*at(30, 17))  # "graphics"
        until("graphics after SSH without a network", lambda s: s[1] > 60)
        press("Escape")
        time.sleep(.5)
        assert g.evaluate("boots") == 1
        press("KeyR")
        g.wait_for_function("boots === 2")
        until("home after the restart", lambda s: s[1] > 3)  # the page cleared the old picture
        time.sleep(2)
        idle = g.inner_text("#speed")
        press("KeyG")
        until("a key after the restart", lambda s: s[1] > 60)
        press("Escape")
        if not phone:  # a key held while the window loses focus is released
            g.keyboard.down("ShiftLeft")
            assert g.evaluate("held.size") == 1
            g.evaluate("dispatchEvent(new Event('blur'))")
            assert g.evaluate("held.size") == 0
            g.mouse.down()
            assert g.evaluate("mouse[2]") == 1
            g.evaluate("dispatchEvent(new Event('blur'))")
            assert g.evaluate("mouse[2]") == 0
            g.mouse.up()
            g.keyboard.up("ShiftLeft")
        if not phone:  # a clicked button gives Space back to the machine, one reached with the keyboard keeps it
            g.evaluate("""() => { self.sent = []; const post = worker.postMessage; worker.postMessage = function (m, ...a) { if (m.key) sent.push(m.key[0]); return post.call(this, m, ...a); }; }""")
            g.click("[data-code=KeyG]")
            g.keyboard.press("Space")
            assert g.evaluate("sent.splice(0)") == [34, 162, 57, 185], f"{kind}: Space after a click on Graphics is not Space"
            g.focus("[data-code=KeyZ]")
            g.keyboard.press("Space")
            assert g.evaluate("sent.splice(0)") == [44, 172], f"{kind}: Space on a focused button does not press it"
            assert g.evaluate("document.activeElement.dataset.code") == "KeyZ", f"{kind}: the keyboard lost its place"
            g.evaluate("document.activeElement.blur()")
        # left alone with the graphics running, the machine pauses, and only a key, a tap or a click wakes it
        pictures = """() => new Promise((done) => { const c = CanvasRenderingContext2D.prototype, put = c.putImageData; let n = 0;
          c.putImageData = function (...a) { n++; return put.apply(this, a); }; setTimeout(() => { c.putImageData = put; done(n); }, 1500); })"""
        g.evaluate("pauseAfter = 1500")
        press("KeyG")
        time.sleep(2.5)
        assert "Paused" in g.inner_text("#speed"), f"{kind}: still running without input: {g.inner_text('#speed')}"
        for wake in (lambda: press("Space"), lambda: tap(*at(40, 12)), lambda: g.evaluate("document.querySelector('h1').click()")):
            wake()
            time.sleep(.5)
            assert "Paused" not in g.inner_text("#speed"), f"{kind}: did not go on"
            assert g.evaluate(pictures) > 3, f"{kind}: no pictures after going on"
            time.sleep(1)
            assert "Paused" in g.inner_text("#speed"), f"{kind}: still running without input: {g.inner_text('#speed')}"
            if not phone:
                g.mouse.move(*at(20, 10))
            assert g.evaluate(pictures) == 0, f"{kind}: pictures while paused"
        g.screenshot(path=OUT / f"{kind}-paused.png", full_page=True)
        g.evaluate("pauseAfter = 180e3")
        assert not g.is_visible("details pre"), "the licences are not closed"
        g.focus("summary")
        g.keyboard.press("Enter")
        assert g.is_visible("details pre"), "Enter does not open the licences"
        for holder in ("Frederic Cambus", "isis agora lovecruft", "The RustCrypto Project Developers", "dlmalloc-", "The Rust Project Developers", "GNU GENERAL PUBLIC LICENSE"):
            assert holder in g.inner_text("details pre"), f"no licence notice for {holder}"
        g.screenshot(path=OUT / f"{kind}-licences.png")
        assert g.evaluate("document.documentElement.scrollWidth <= innerWidth"), "sideways scrolling with the licences open"
        hide = lambda on: g.evaluate("""(on) => { Object.defineProperty(document, 'hidden', { value: on, configurable: true });
          document.dispatchEvent(new Event('visibilitychange')); }""", on)
        g.evaluate("pauseAfter = 800")  # started in a hidden tab: it waits, and goes on by itself
        hide(True)
        g.evaluate("boot()")
        time.sleep(1.5)
        assert look()[1] == 1, "the machine runs in a hidden tab"
        g.evaluate("pauseAfter = 180e3")
        hide(False)
        until("home screen once the tab is shown", lambda s: s[1] > 3)
        g.evaluate("fail('a test')")  # a stopped machine stays stopped, and keeps saying why
        hide(True)
        hide(False)
        time.sleep(1.5)
        assert "a test" in g.inner_text("#speed"), f"{kind}: the reason is gone: {g.inner_text('#speed')}"
        assert not errors, errors
        print(f"{kind:9} ok: home screen {boot:.1f} s after opening; tunnel drawn {frames:.0f} times/s; {speed} | after restart: {idle}")
    finally:
        b.close()


with sync_playwright() as p:
    for kind in sys.argv[1:] or ["chromium", "firefox", "webkit", "phone"]:
        check(p, kind)
