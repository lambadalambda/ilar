#!/usr/bin/env python3
"""Hidden test runner for the tallyd task (see ../SPEC.md).

Usage: python3 run_tests.py WORK_DIR

Each test gets its own server process and its own empty data directory, so
the tests are independent. The last line on stdout is always one JSON
object: {"passed": N, "total": M, "failed": [names]}. The exit code is 0.
Details of failures go to stderr.
"""
import atexit
import itertools
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

KEY = "sk_test_tallyd"
START_TIMEOUT = 10.0      # first starts; drops to FAST_START after repeated start timeouts
FAST_START = 1.5
REQUEST_TIMEOUT = 5.0     # drops to FAST_REQUEST after repeated request timeouts
FAST_REQUEST = 1.0
GLOBAL_BUDGET = 600.0     # after this many seconds, the remaining tests fail without a run
FAR_FUTURE = 99999999999

TESTS = []
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
UNIQUE = itertools.count(1)


class Fail(AssertionError):
    pass


def test(area, env=None):
    def register(func):
        TESTS.append((area, func, env or {}))
        return func
    return register


def same(a, b):
    """Strict JSON equality: true is not 1, and 1 is not 1.0."""
    return json.dumps(a, sort_keys=True) == json.dumps(b, sort_keys=True)


def eq(actual, expected, what):
    if not same(actual, expected):
        raise Fail(f"{what}: expected {json.dumps(expected)}, got {json.dumps(actual)}")


def check(condition, what):
    if not condition:
        raise Fail(what)


def is_int(value):
    return isinstance(value, int) and not isinstance(value, bool)


class Resp:
    def __init__(self, status, headers, raw):
        self.status = status
        self.headers = {name.lower(): value for name, value in headers.items()}
        try:
            self.json = json.loads(raw.decode("utf-8"))
        except ValueError:
            self.json = None

    def __repr__(self):
        return f"<{self.status} {json.dumps(self.json)[:300]}>"


# ------------------------------------------------------------------- harness


class Harness:
    """Starts and kills server processes. Every wait has a limit."""

    def __init__(self, work_dir):
        self.work_dir = work_dir
        self.proc = None
        self.port = None
        self.env_extra = {}
        self.start_timeouts = 0
        self.request_timeouts = 0
        atexit.register(self.stop)

    def start(self, data_dir, env_extra=None):
        if env_extra is not None:
            self.env_extra = env_extra
        if not os.path.isfile(os.path.join(self.work_dir, "server.py")):
            raise Fail("server.py is missing")
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            self.port = probe.getsockname()[1]
        env = {k: v for k, v in os.environ.items() if k != "TALLYD_API_KEYS"}
        env.update(self.env_extra)
        self.proc = subprocess.Popen(
            [sys.executable, "server.py", "--port", str(self.port), "--data", data_dir],
            cwd=self.work_dir, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, start_new_session=True)
        deadline = time.monotonic() + (START_TIMEOUT if self.start_timeouts < 2 else FAST_START)
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise Fail(f"server exited with code {self.proc.returncode} at start")
            try:
                with OPENER.open(f"http://127.0.0.1:{self.port}/health", timeout=1.0) as response:
                    if response.status == 200:
                        self.start_timeouts = 0
                        return
            except (OSError, ValueError):
                pass
            time.sleep(0.02)
        self.start_timeouts += 1
        self.stop()
        raise Fail("server did not answer /health in time")

    def stop(self):
        """SIGKILL, as the specification permits between requests."""
        proc, self.proc = self.proc, None
        if proc is None:
            return
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        try:
            proc.kill()
            proc.wait(timeout=5)
        except (OSError, subprocess.TimeoutExpired):
            pass

    def request(self, method, path, data, headers):
        if self.proc is None:
            raise Fail("server is not running")
        request = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}", data=data, headers=headers,
                                         method=method)
        timeout = REQUEST_TIMEOUT if self.request_timeouts < 3 else FAST_REQUEST
        try:
            with OPENER.open(request, timeout=timeout) as response:
                return Resp(response.status, response.headers, response.read())
        except urllib.error.HTTPError as err:
            return Resp(err.code, err.headers, err.read())
        except (socket.timeout, TimeoutError) as err:
            self.request_timeouts += 1
            raise Fail(f"{method} {path}: timeout") from err
        except Exception as err:  # connection errors, bad HTTP
            if "timed out" in str(err):
                self.request_timeouts += 1
            raise Fail(f"{method} {path}: {type(err).__name__}: {err}") from err


class T:
    """What a test sees: an HTTP client, and a restart of its server."""

    def __init__(self, harness, data_dir):
        self.harness = harness
        self.data_dir = data_dir

    def call(self, method, path, body=None, q=None, *, key=KEY, headers=None, raw=None, idem=None):
        headers = dict(headers or {})
        if key is not None:
            headers["Authorization"] = f"Bearer {key}"
        if idem is not None:
            headers["Idempotency-Key"] = idem
        data = raw
        if body is not None:
            data = json.dumps(body).encode("utf-8")
        if data is not None:
            headers["Content-Type"] = "application/json"
        if q:
            path = path + "?" + urllib.parse.urlencode(q)
        return self.harness.request(method, path, data, headers)

    def get(self, path, q=None):
        return self.call("GET", path, q=q)

    def post(self, path, body, idem=None):
        return self.call("POST", path, body, idem=idem)

    def patch(self, path, body):
        return self.call("PATCH", path, body)

    def delete(self, path):
        return self.call("DELETE", path)

    def restart(self):
        self.harness.stop()
        self.harness.start(self.data_dir)


def ok(resp, status=200):
    check(resp.status == status and isinstance(resp.json, dict), f"expected {status}, got {resp!r}")
    return resp.json


def err(resp, status, code, param=None):
    error = resp.json.get("error") if isinstance(resp.json, dict) else None
    check(resp.status == status and isinstance(error, dict) and error.get("code") == code,
          f"expected {status} {code}, got {resp!r}")
    if param is not None:
        eq(error.get("param"), param, f"param of {code}")


# ------------------------------------------------------------------ builders


def mk_customer(t, **fields):
    fields.setdefault("email", f"user{next(UNIQUE)}@example.com")
    return ok(t.post("/v1/customers", fields), 201)


def mk_product(t, name="Widget", **fields):
    return ok(t.post("/v1/products", dict(fields, name=name)), 201)


def mk_price(t, product, unit_amount=1000, currency="usd", **fields):
    return ok(t.post("/v1/prices", dict(fields, product=product, unit_amount=unit_amount, currency=currency)), 201)


def mk_invoice(t, customer=None, currency="usd", **fields):
    customer = customer or mk_customer(t)["id"]
    return ok(t.post("/v1/invoices", dict(fields, customer=customer, currency=currency)), 201)


def add_line(t, invoice, unit_amount, quantity=1, description="Item"):
    body = {"description": description, "unit_amount": unit_amount, "quantity": quantity}
    return ok(t.post(f"/v1/invoices/{invoice}/lines", body), 201)


def finalize(t, invoice):
    return ok(t.post(f"/v1/invoices/{invoice}/finalize", {}))


def open_invoice(t, amount=1000, customer=None, currency="usd"):
    invoice = mk_invoice(t, customer, currency)
    add_line(t, invoice["id"], amount)
    invoice = finalize(t, invoice["id"])
    eq(invoice["status"], "open", "status after finalize")
    return invoice


def pay(t, invoice, amount, **fields):
    return ok(t.post("/v1/payments", dict(fields, invoice=invoice, amount=amount)), 201)


def refund(t, payment, amount=None, **fields):
    body = dict(fields, payment=payment)
    if amount is not None:
        body["amount"] = amount
    return ok(t.post("/v1/refunds", body), 201)


def get_invoice(t, invoice):
    return ok(t.get(f"/v1/invoices/{invoice}"))


def list_all(t, path, q=None):
    """Walks all pages of a list with limit=100."""
    q = dict(q or {}, limit=100)
    items = []
    for _ in range(50):
        page = ok(t.get(path, q))
        check(isinstance(page.get("data"), list), f"list data of {path}")
        items.extend(page["data"])
        if not page.get("has_more") or not page["data"]:
            return items
        q["starting_after"] = page["data"][-1]["id"]
    raise Fail(f"{path}: pagination does not end")


def ids(items):
    return [item["id"] for item in items]


def event_types(t, **q):
    return [event["type"] for event in list_all(t, "/v1/events", q)]


def totals(invoice):
    return [invoice[k] for k in ("subtotal", "discount_amount", "tax_amount", "total")]


def priced(t, lines, **fields):
    """A draft invoice with custom lines [(quantity, unit_amount)]; returns it after the last line."""
    invoice = mk_invoice(t, **fields)
    for quantity, unit_amount in lines:
        invoice = add_line(t, invoice["id"], unit_amount, quantity)
    return invoice


# ------------------------------------------------------ 1. protocol and auth


@test("protocol")
def test_health_without_auth(t):
    resp = t.call("GET", "/health", key=None)
    eq(resp.status, 200, "status")
    eq(resp.json, {"status": "ok"}, "body")


@test("protocol")
def test_auth_required(t):
    err(t.call("GET", "/v1/customers", key=None), 401, "unauthorized")
    err(t.call("GET", "/v1/customers", key="sk_wrong"), 401, "unauthorized")
    err(t.call("GET", "/v1/customers", key=None, headers={"Authorization": KEY}), 401, "unauthorized")
    err(t.call("DELETE", "/v1/customers/cus_unknown", key=None), 401, "unauthorized")
    ok(t.get("/v1/customers"))


@test("protocol", env={"TALLYD_API_KEYS": " sk_live_one , sk_live_two,"})
def test_auth_keys_from_env(t):
    ok(t.call("GET", "/v1/customers", key="sk_live_one"))
    ok(t.call("GET", "/v1/customers", key="sk_live_two"))
    err(t.call("GET", "/v1/customers", key=KEY), 401, "unauthorized")


@test("protocol")
def test_auth_checked_before_route(t):
    err(t.call("GET", "/v1/nope", key=None), 401, "unauthorized")
    err(t.call("DELETE", "/v1/events", key="sk_wrong"), 401, "unauthorized")
    err(t.get("/v1/nope"), 404, "not_found")


@test("protocol")
def test_method_not_allowed(t):
    err(t.call("DELETE", "/v1/customers"), 405, "method_not_allowed")
    err(t.call("DELETE", "/v1/events"), 405, "method_not_allowed")
    err(t.call("DELETE", "/v1/products/abc"), 405, "method_not_allowed")
    err(t.call("GET", "/v1/invoices/abc/finalize"), 405, "method_not_allowed")


@test("protocol")
def test_invalid_json_body(t):
    err(t.call("POST", "/v1/customers", raw=b"{not json"), 400, "invalid_json")
    err(t.call("POST", "/v1/customers", raw=b"[1, 2]"), 400, "invalid_json")
    err(t.call("POST", "/v1/customers", raw=b'"text"'), 400, "invalid_json")
    customer = mk_customer(t)
    err(t.call("PATCH", f"/v1/customers/{customer['id']}", raw=b"{"), 400, "invalid_json")


@test("protocol")
def test_error_body_shape(t):
    for resp, code, param in ((t.post("/v1/customers", {}), "validation_error", "email"),
                              (t.get("/v1/nope"), "not_found", None),
                              (t.get("/v1/customers/cus_unknown"), "not_found", None),
                              (t.call("GET", "/v1/customers", key=None), "unauthorized", None)):
        check(isinstance(resp.json, dict) and isinstance(resp.json.get("error"), dict), f"error body: {resp!r}")
        error = resp.json["error"]
        eq(error.get("code"), code, "code")
        check("param" in error, "param key is present")
        eq(error["param"], param, "param")
        check(isinstance(error.get("message"), str) and error["message"], "message is a non-empty string")
        check(resp.headers.get("content-type", "").startswith("application/json"), "content type of an error")
    resp = t.get("/v1/customers")
    check(resp.headers.get("content-type", "").startswith("application/json"), "content type")


# -------------------------------------------------------------- 2. customers


@test("customers")
def test_customer_create_defaults(t):
    customer = ok(t.post("/v1/customers", {"email": "Ada@Example.COM"}), 201)
    check(isinstance(customer.get("id"), str) and customer["id"].startswith("cus_"), "id prefix")
    check(is_int(customer.get("created")), "created is an integer")
    expected = {"id": customer["id"], "object": "customer", "email": "ada@example.com", "name": None,
                "metadata": {}, "deleted": False, "created": customer["created"]}
    eq(customer, expected, "customer")
    eq(ok(t.get(f"/v1/customers/{customer['id']}")), expected, "customer read back")


@test("customers")
def test_customer_create_validation(t):
    for body, param in (({}, "email"), ({"email": "nope"}, "email"), ({"email": "a@"}, "email"),
                        ({"email": "@b.c"}, "email"), ({"email": "a b@c.de"}, "email"),
                        ({"email": "a@b@c.de"}, "email"), ({"email": 5}, "email"),
                        ({"email": "v@example.com", "name": ""}, "name"),
                        ({"email": "v@example.com", "name": "n" * 101}, "name"),
                        ({"email": "v@example.com", "name": 7}, "name")):
        err(t.post("/v1/customers", body), 400, "validation_error", param)
    eq(list_all(t, "/v1/customers"), [], "no customer was created")
    customer = ok(t.post("/v1/customers", {"email": "v@example.com", "name": "n" * 100}), 201)
    eq(customer["name"], "n" * 100, "name")


@test("customers")
def test_validation_reports_first_invalid_field(t):
    err(t.post("/v1/customers", {"email": "bad", "name": "", "metadata": 5}), 400, "validation_error", "email")
    err(t.post("/v1/customers", {"name": "", "metadata": 5}), 400, "validation_error", "email")
    err(t.post("/v1/customers", {"email": "f@example.com", "name": "", "metadata": 5}), 400, "validation_error",
        "name")
    err(t.post("/v1/customers", {"email": "f@example.com", "name": "N", "metadata": 5}), 400, "validation_error",
        "metadata")


@test("customers")
def test_customer_metadata_limits(t):
    for metadata in ({f"k{i}": "v" for i in range(11)}, {"k": "v" * 201}, {"k": 1}, {"k" * 41: "v"},
                     {"": "v"}, ["a"], "text"):
        err(t.post("/v1/customers", {"email": "m@example.com", "metadata": metadata}), 400, "validation_error",
            "metadata")
    metadata = {f"k{i}": "v" for i in range(8)}
    metadata.update({"k" * 40: "v" * 200, "empty": ""})
    customer = ok(t.post("/v1/customers", {"email": "m@example.com", "metadata": metadata}), 201)
    eq(customer["metadata"], metadata, "metadata")


@test("customers")
def test_customer_email_unique(t):
    first = mk_customer(t, email="dup@example.com")
    err(t.post("/v1/customers", {"email": "dup@example.com"}), 409, "email_taken")
    err(t.post("/v1/customers", {"email": "DUP@Example.com"}), 409, "email_taken")
    second = mk_customer(t, email="other@example.com")
    err(t.patch(f"/v1/customers/{second['id']}", {"email": "Dup@example.com"}), 409, "email_taken")
    eq(ok(t.patch(f"/v1/customers/{second['id']}", {"email": "other@example.com"}))["email"], "other@example.com",
       "own email is not a conflict")
    eq(ok(t.patch(f"/v1/customers/{second['id']}", {"email": "New@Example.com"}))["email"], "new@example.com",
       "new email")
    eq(ok(t.get(f"/v1/customers/{first['id']}"))["email"], "dup@example.com", "first customer")


@test("customers")
def test_customer_update(t):
    customer = mk_customer(t, name="Old", metadata={"a": "1", "b": "2"})
    path = f"/v1/customers/{customer['id']}"
    updated = ok(t.patch(path, {"name": "New", "metadata": {"c": "3"}}))
    eq(updated, dict(customer, name="New", metadata={"c": "3"}), "after the first update")
    updated = ok(t.patch(path, {"name": None}))
    eq(updated, dict(customer, name=None, metadata={"c": "3"}), "after name: null")
    eq(ok(t.get(path)), updated, "read back")
    err(t.patch(path, {"name": ""}), 400, "validation_error", "name")
    err(t.patch("/v1/customers/cus_unknown", {"name": "X"}), 404, "not_found")


@test("customers")
def test_customer_soft_delete(t):
    customer = mk_customer(t, email="gone@example.com", name="Gone")
    keep = mk_customer(t)
    path = f"/v1/customers/{customer['id']}"
    eq(ok(t.delete(path)), dict(customer, deleted=True), "delete response")
    eq(ok(t.get(path)), dict(customer, deleted=True), "deleted customer can be read")
    err(t.delete(path), 409, "customer_deleted")
    err(t.patch(path, {"name": "Back"}), 409, "customer_deleted")
    err(t.post("/v1/invoices", {"customer": customer["id"], "currency": "usd"}), 409, "customer_deleted")
    eq(ids(list_all(t, "/v1/customers")), [keep["id"]], "list without deleted")
    eq(ids(list_all(t, "/v1/customers", {"include_deleted": "true"})), [customer["id"], keep["id"]],
       "list with deleted")
    again = ok(t.post("/v1/customers", {"email": "gone@example.com"}), 201)
    check(again["id"] != customer["id"], "the new customer has a new id")


@test("customers")
def test_customer_delete_blocked_by_unsettled_invoices(t):
    customer = mk_customer(t)
    path = f"/v1/customers/{customer['id']}"
    invoice = mk_invoice(t, customer["id"])
    err(t.delete(path), 409, "customer_has_unsettled_invoices")
    add_line(t, invoice["id"], 500)
    finalize(t, invoice["id"])
    err(t.delete(path), 409, "customer_has_unsettled_invoices")
    eq(ok(t.get(path))["deleted"], False, "still not deleted")
    pay(t, invoice["id"], 500)
    eq(ok(t.delete(path))["deleted"], True, "deleted after the invoice is paid")


# --------------------------------------------------- 3. products and prices


@test("catalog")
def test_product_create_and_update(t):
    product = ok(t.post("/v1/products", {"name": "Widget"}), 201)
    check(isinstance(product.get("id"), str) and product["id"].startswith("prod_"), "id prefix")
    check(is_int(product.get("created")), "created is an integer")
    expected = {"id": product["id"], "object": "product", "name": "Widget", "description": None, "active": True,
                "created": product["created"]}
    eq(product, expected, "product")
    path = f"/v1/products/{product['id']}"
    eq(ok(t.patch(path, {"name": "Gadget", "description": "Shiny"})), dict(expected, name="Gadget", description="Shiny"),
       "after update")
    eq(ok(t.patch(path, {"description": None})), dict(expected, name="Gadget"), "after description: null")
    eq(ok(t.get(path)), dict(expected, name="Gadget"), "read back")
    err(t.patch("/v1/products/prod_unknown", {"name": "X"}), 404, "not_found")


@test("catalog")
def test_product_validation(t):
    for body, param in (({}, "name"), ({"name": ""}, "name"), ({"name": 5}, "name"), ({"name": "n" * 101}, "name"),
                        ({"name": "ok", "description": 5}, "description"),
                        ({"name": "ok", "description": "d" * 501}, "description"),
                        ({"name": "ok", "active": "yes"}, "active"), ({"name": "ok", "active": 1}, "active"),
                        ({"name": "", "active": "yes"}, "name")):
        err(t.post("/v1/products", body), 400, "validation_error", param)
    product = ok(t.post("/v1/products", {"name": "ok", "description": "", "active": False}), 201)
    eq([product["description"], product["active"]], ["", False], "description and active")
    err(t.patch(f"/v1/products/{product['id']}", {"active": None}), 400, "validation_error", "active")


@test("catalog")
def test_price_create(t):
    product = mk_product(t)
    price = ok(t.post("/v1/prices", {"product": product["id"], "currency": "eur", "unit_amount": 1250}), 201)
    check(isinstance(price.get("id"), str) and price["id"].startswith("price_"), "id prefix")
    check(is_int(price.get("created")), "created is an integer")
    expected = {"id": price["id"], "object": "price", "product": product["id"], "currency": "eur",
                "unit_amount": 1250, "active": True, "created": price["created"]}
    eq(price, expected, "price")
    eq(ok(t.get(f"/v1/prices/{price['id']}")), expected, "read back")
    err(t.get("/v1/prices/price_unknown"), 404, "not_found")


@test("catalog")
def test_price_validation(t):
    product = mk_product(t)["id"]
    good = {"product": product, "currency": "usd", "unit_amount": 100}
    cases = [({"currency": "usd", "unit_amount": 100}, "product"), (dict(good, product="prod_unknown"), "product"),
             (dict(good, product=5), "product"), (dict(good, currency="USD"), "currency"),
             (dict(good, currency="us"), "currency"), (dict(good, currency="usdx"), "currency"),
             ({"product": product, "unit_amount": 100}, "currency"), ({"product": product, "currency": "usd"}, "unit_amount")]
    cases += [(dict(good, unit_amount=value), "unit_amount") for value in (-1, 1.5, "5", True, 100000000, None)]
    cases += [({"product": "prod_unknown", "currency": "USD", "unit_amount": -1}, "product"),
              (dict(good, currency="USD", unit_amount=-1), "currency"), (dict(good, active="no"), "active")]
    for body, param in cases:
        err(t.post("/v1/prices", body), 400, "validation_error", param)
    eq(ok(t.post("/v1/prices", dict(good, unit_amount=0)), 201)["unit_amount"], 0, "zero is a valid amount")
    eq(ok(t.post("/v1/prices", dict(good, unit_amount=99999999)), 201)["unit_amount"], 99999999, "largest amount")


@test("catalog")
def test_price_immutable_fields(t):
    product = mk_product(t)["id"]
    price = mk_price(t, product, 700, "usd")
    path = f"/v1/prices/{price['id']}"
    err(t.patch(path, {"unit_amount": 900}), 400, "validation_error", "unit_amount")
    err(t.patch(path, {"currency": "usd"}), 400, "validation_error", "currency")
    err(t.patch(path, {"product": product}), 400, "validation_error", "product")
    err(t.patch(path, {"active": False, "unit_amount": 900, "currency": "eur"}), 400, "validation_error", "currency")
    eq(ok(t.get(path)), price, "the price did not change")
    eq(ok(t.patch(path, {"active": False})), dict(price, active=False), "active can change")
    eq(ok(t.patch(path, {"active": True})), price, "and change back")


@test("catalog")
def test_product_archive_deactivates_prices(t):
    product = mk_product(t)["id"]
    other = mk_product(t, "Other")["id"]
    first, second = mk_price(t, product, 100), mk_price(t, product, 200, "eur")
    untouched = mk_price(t, other, 300)
    eq(ok(t.patch(f"/v1/products/{product}", {"active": False}))["active"], False, "product is archived")
    for price in (first, second):
        eq(ok(t.get(f"/v1/prices/{price['id']}")), dict(price, active=False), "price of the archived product")
    eq(ok(t.get(f"/v1/prices/{untouched['id']}")), untouched, "price of another product")
    eq(ok(t.patch(f"/v1/products/{product}", {"active": True}))["active"], True, "product is active again")
    eq(ok(t.get(f"/v1/prices/{first['id']}"))["active"], False, "prices stay inactive")


@test("catalog")
def test_product_inactive_conflicts(t):
    product = mk_product(t)["id"]
    price = mk_price(t, product)
    ok(t.patch(f"/v1/products/{product}", {"active": False}))
    body = {"product": product, "currency": "usd", "unit_amount": 100}
    err(t.post("/v1/prices", body), 409, "product_inactive")
    err(t.post("/v1/prices", dict(body, active=False)), 409, "product_inactive")
    err(t.post("/v1/prices", dict(body, currency="USD")), 400, "validation_error", "currency")
    path = f"/v1/prices/{price['id']}"
    err(t.patch(path, {"active": True}), 409, "product_inactive")
    eq(ok(t.patch(path, {"active": False}))["active"], False, "to keep it inactive is not a conflict")
    ok(t.patch(f"/v1/products/{product}", {"active": True}))
    eq(ok(t.patch(path, {"active": True}))["active"], True, "price can be active again")
    eq(len(list_all(t, "/v1/prices", {"product": product})), 1, "no price was created by the failed requests")


# --------------------------------------------------------------- 4. invoices


@test("invoices")
def test_invoice_create_defaults(t):
    customer = mk_customer(t)["id"]
    invoice = ok(t.post("/v1/invoices", {"customer": customer, "currency": "usd"}), 201)
    check(isinstance(invoice.get("id"), str) and invoice["id"].startswith("inv_"), "id prefix")
    check(is_int(invoice.get("created")), "created is an integer")
    expected = {"id": invoice["id"], "object": "invoice", "customer": customer, "status": "draft", "number": None,
                "currency": "usd", "memo": None, "tax_rate_bps": 0, "discount": None, "lines": [], "subtotal": 0,
                "discount_amount": 0, "tax_amount": 0, "total": 0, "amount_paid": 0, "amount_refunded": 0,
                "amount_due": 0, "created": invoice["created"]}
    eq(invoice, expected, "invoice")
    eq(get_invoice(t, invoice["id"]), expected, "read back")
    err(t.get("/v1/invoices/inv_unknown"), 404, "not_found")


@test("invoices")
def test_invoice_create_validation(t):
    customer = mk_customer(t)["id"]
    good = {"customer": customer, "currency": "usd"}
    cases = [({"currency": "usd"}, "customer"), (dict(good, customer="cus_unknown"), "customer"),
             ({"customer": customer}, "currency"), (dict(good, currency="USD"), "currency"),
             ({"customer": "cus_unknown", "currency": "USD"}, "customer"),
             (dict(good, currency="USD", tax_rate_bps=-1), "currency")]
    cases += [(dict(good, tax_rate_bps=value), "tax_rate_bps") for value in (-1, 10001, "5", 1.5, None)]
    cases += [(dict(good, discount=value), "discount") for value in (
        {"kind": "percent", "value": 0}, {"kind": "percent", "value": 10001}, {"kind": "half", "value": 5},
        {"kind": "fixed"}, {"kind": "fixed", "value": 0}, {"kind": "fixed", "value": "5"}, {"value": 5}, "ten", 5)]
    cases += [(dict(good, memo="m" * 501), "memo"), (dict(good, memo=5), "memo"),
              (dict(good, tax_rate_bps=-1, discount="ten"), "tax_rate_bps")]
    for body, param in cases:
        err(t.post("/v1/invoices", body), 400, "validation_error", param)
    eq(list_all(t, "/v1/invoices"), [], "no invoice was created")
    body = dict(good, tax_rate_bps=10000, discount={"kind": "fixed", "value": 5, "note": "x"}, memo="")
    invoice = ok(t.post("/v1/invoices", body), 201)
    eq([invoice["tax_rate_bps"], invoice["discount"], invoice["memo"]], [10000, {"kind": "fixed", "value": 5}, ""],
       "tax, discount and memo")


@test("invoices")
def test_line_from_price(t):
    product = mk_product(t, "Gadget")["id"]
    price = mk_price(t, product, 1500)["id"]
    invoice = mk_invoice(t)
    path = f"/v1/invoices/{invoice['id']}/lines"
    result = ok(t.post(path, {"price": price, "quantity": 3}), 201)
    eq(result["object"], "invoice", "the response is the invoice")
    eq(len(result["lines"]), 1, "number of lines")
    line = result["lines"][0]
    check(isinstance(line.get("id"), str) and line["id"].startswith("li_"), "line id prefix")
    eq(line, {"id": line["id"], "object": "line_item", "price": price, "description": "Gadget", "quantity": 3,
              "unit_amount": 1500, "amount": 4500}, "line")
    eq(result["subtotal"], 4500, "subtotal")
    result = ok(t.post(path, {"price": price, "description": "Second"}), 201)
    eq([(l["description"], l["quantity"], l["amount"]) for l in result["lines"]],
       [("Gadget", 3, 4500), ("Second", 1, 1500)], "lines in the order they were added")
    ok(t.patch(f"/v1/products/{product}", {"name": "Renamed"}))
    eq(get_invoice(t, invoice["id"])["lines"][0]["description"], "Gadget", "line keeps its description")


@test("invoices")
def test_line_validation(t):
    product = mk_product(t)["id"]
    price = mk_price(t, product)["id"]
    invoice = mk_invoice(t)["id"]
    path = f"/v1/invoices/{invoice}/lines"
    custom = {"description": "Fee", "unit_amount": 100}
    cases = [({"price": price, "unit_amount": 100}, "price"), ({"description": "Fee"}, "price"), ({}, "price"),
             ({"price": "price_unknown"}, "price"), ({"price": 5}, "price"),
             ({"price": "price_unknown", "quantity": 0}, "price"), ({"unit_amount": 100}, "description"),
             (dict(custom, description=""), "description"), (dict(custom, description="d" * 201), "description"),
             ({"price": price, "description": ""}, "description"), (dict(custom, unit_amount=-1), "unit_amount"),
             (dict(custom, unit_amount="100"), "unit_amount"), (dict(custom, unit_amount=100000000), "unit_amount"),
             ({"unit_amount": -1, "quantity": 0}, "description"), (dict(custom, unit_amount=-1, quantity=0), "unit_amount")]
    cases += [(dict(custom, quantity=value), "quantity") for value in (0, 10001, "2", 1.5)]
    cases += [({"price": price, "quantity": 0}, "quantity")]
    for body, param in cases:
        err(t.post(path, body), 400, "validation_error", param)
    eq(get_invoice(t, invoice)["lines"], [], "no line was added")
    err(t.post("/v1/invoices/inv_unknown/lines", custom), 404, "not_found")
    eq(len(ok(t.post(path, dict(custom, quantity=10000, unit_amount=0)), 201)["lines"]), 1, "a valid line")


@test("invoices")
def test_line_price_conflicts(t):
    product = mk_product(t)["id"]
    inactive = mk_price(t, product, 100, "usd", active=False)["id"]
    euro = mk_price(t, product, 100, "eur")["id"]
    inactive_euro = mk_price(t, product, 100, "eur", active=False)["id"]
    invoice = mk_invoice(t, currency="usd")["id"]
    path = f"/v1/invoices/{invoice}/lines"
    err(t.post(path, {"price": inactive}), 409, "price_inactive")
    err(t.post(path, {"price": euro}), 409, "currency_mismatch")
    err(t.post(path, {"price": inactive_euro}), 409, "price_inactive")
    err(t.post(path, {"price": euro, "quantity": 0}), 400, "validation_error", "quantity")
    eq(get_invoice(t, invoice)["lines"], [], "no line was added")


@test("invoices")
def test_line_update_and_delete(t):
    invoice = priced(t, [(1, 100), (2, 200), (3, 300)])
    other = priced(t, [(1, 50)])
    first, second, third = ids(invoice["lines"])
    base = f"/v1/invoices/{invoice['id']}/lines"
    result = ok(t.patch(f"{base}/{second}", {"quantity": 5, "description": "Changed"}))
    eq(result["object"], "invoice", "the response is the invoice")
    eq([(l["id"], l["description"], l["quantity"], l["unit_amount"], l["amount"]) for l in result["lines"]],
       [(first, "Item", 1, 100, 100), (second, "Changed", 5, 200, 1000), (third, "Item", 3, 300, 900)], "lines")
    eq(result["subtotal"], 2000, "subtotal after update")
    err(t.patch(f"{base}/{second}", {"quantity": 0}), 400, "validation_error", "quantity")
    err(t.patch(f"{base}/{second}", {"description": ""}), 400, "validation_error", "description")
    err(t.patch(f"{base}/li_unknown", {"quantity": 2}), 404, "not_found")
    err(t.patch(f"{base}/{other['lines'][0]['id']}", {"quantity": 2}), 404, "not_found")
    result = ok(t.delete(f"{base}/{first}"))
    eq(ids(result["lines"]), [second, third], "lines after delete")
    eq(result["subtotal"], 1900, "subtotal after delete")
    err(t.delete(f"{base}/{first}"), 404, "not_found")
    eq(get_invoice(t, invoice["id"]), result, "read back")


@test("invoices")
def test_invoice_update(t):
    customer = mk_customer(t)["id"]
    invoice = mk_invoice(t, customer, memo="first")
    path = f"/v1/invoices/{invoice['id']}"
    updated = ok(t.patch(path, {"tax_rate_bps": 1000, "discount": {"kind": "fixed", "value": 100}, "memo": "second"}))
    eq(updated, dict(invoice, tax_rate_bps=1000, discount={"kind": "fixed", "value": 100}, memo="second"),
       "after update")
    updated = ok(t.patch(path, {"discount": None}))
    eq([updated["discount"], updated["memo"], updated["tax_rate_bps"]], [None, "second", 1000], "discount: null")
    eq(ok(t.patch(path, {"memo": None}))["memo"], None, "memo: null")
    err(t.patch(path, {"customer": customer}), 400, "validation_error", "customer")
    err(t.patch(path, {"currency": "usd"}), 400, "validation_error", "currency")
    err(t.patch(path, {"tax_rate_bps": 10001}), 400, "validation_error", "tax_rate_bps")
    err(t.patch(path, {"tax_rate_bps": 10001, "currency": "eur"}), 400, "validation_error", "currency")
    eq(get_invoice(t, invoice["id"]), dict(invoice, tax_rate_bps=1000, memo=None), "read back")


@test("invoices")
def test_invoice_delete(t):
    customer = mk_customer(t)["id"]
    draft = mk_invoice(t, customer)["id"]
    kept = open_invoice(t, 500, customer)["id"]
    eq(ok(t.delete(f"/v1/invoices/{draft}")), {"id": draft, "object": "invoice", "deleted": True}, "delete response")
    err(t.get(f"/v1/invoices/{draft}"), 404, "not_found")
    err(t.delete(f"/v1/invoices/{draft}"), 404, "not_found")
    eq(ids(list_all(t, "/v1/invoices", {"customer": customer})), [kept], "list after delete")
    err(t.delete(f"/v1/invoices/{kept}"), 409, "invoice_not_draft")
    eq(get_invoice(t, kept)["status"], "open", "the open invoice is still there")


@test("invoices")
def test_invoice_list_filters(t):
    alice, bob = mk_customer(t)["id"], mk_customer(t)["id"]
    draft = mk_invoice(t, alice)["id"]
    opened = open_invoice(t, 500, alice)["id"]
    paid = open_invoice(t, 500, alice)["id"]
    pay(t, paid, 500)
    euro = open_invoice(t, 500, alice, "eur")["id"]
    foreign = mk_invoice(t, bob)["id"]
    for q, expected in (({"customer": alice}, [draft, opened, paid, euro]),
                        ({"customer": alice, "status": "open"}, [opened, euro]),
                        ({"customer": alice, "status": "paid"}, [paid]), ({"status": "draft"}, [draft, foreign]),
                        ({"currency": "eur"}, [euro]), ({"customer": bob, "currency": "eur"}, []),
                        ({"customer": "cus_unknown"}, []), ({"status": "void"}, [])):
        eq(ids(list_all(t, "/v1/invoices", q)), expected, f"invoices for {q}")
    err(t.get("/v1/invoices", {"status": "bogus"}), 400, "validation_error", "status")


# ----------------------------------------------------------------- 5. totals


@test("totals")
def test_totals_with_discount_and_tax(t):
    invoice = priced(t, [(2, 3000), (1, 4000)], tax_rate_bps=1900, discount={"kind": "percent", "value": 1500})
    eq([(l["price"], l["quantity"], l["unit_amount"], l["amount"]) for l in invoice["lines"]],
       [(None, 2, 3000, 6000), (None, 1, 4000, 4000)], "custom lines")
    eq(totals(invoice), [10000, 1500, 1615, 10115], "subtotal, discount, tax, total")
    eq(invoice["amount_due"], 10115, "amount_due of a draft")
    eq(totals(priced(t, [(3, 1500)], tax_rate_bps=1900, discount={"kind": "percent", "value": 1000})),
       [4500, 450, 770, 4820], "the example of the specification")


@test("totals")
def test_tax_rounds_half_up(t):
    for amount, bps, tax in ((250, 100, 3), (50, 100, 1), (150, 100, 2), (450, 100, 5), (5, 5000, 3), (1, 5000, 1)):
        eq(totals(priced(t, [(1, amount)], tax_rate_bps=bps)), [amount, 0, tax, amount + tax], f"{amount} at {bps} bps")


@test("totals")
def test_tax_rounds_to_nearest(t):
    for amount, bps, tax in ((333, 1900, 63), (999, 750, 75), (1049, 100, 10), (1051, 100, 11), (99999999, 1, 10000),
                             (777, 10000, 777), (777, 0, 0)):
        eq(totals(priced(t, [(1, amount)], tax_rate_bps=bps)), [amount, 0, tax, amount + tax], f"{amount} at {bps} bps")


@test("totals")
def test_percent_discount_rounds_half_up(t):
    for amount, bps, discount in ((125, 1000, 13), (45, 1000, 5), (333, 3333, 111), (1004, 100, 10), (800, 10000, 800)):
        invoice = priced(t, [(1, amount)], discount={"kind": "percent", "value": bps})
        eq(totals(invoice), [amount, discount, 0, amount - discount], f"{amount} with {bps} bps discount")
    invoice = priced(t, [(1, 125)], discount={"kind": "percent", "value": 1000}, tax_rate_bps=1250)
    eq(totals(invoice), [125, 13, 14, 126], "tax is computed on the discounted amount")


@test("totals")
def test_fixed_discount(t):
    eq(totals(priced(t, [(1, 300)], discount={"kind": "fixed", "value": 100}, tax_rate_bps=1000)), [300, 100, 20, 220],
       "fixed discount")
    eq(totals(priced(t, [(1, 300)], discount={"kind": "fixed", "value": 500}, tax_rate_bps=1900)), [300, 300, 0, 0],
       "fixed discount larger than the subtotal")
    invoice = priced(t, [(1, 300)], discount={"kind": "fixed", "value": 500})
    invoice = add_line(t, invoice["id"], 400)
    eq(totals(invoice), [700, 500, 0, 200], "the limit follows the subtotal")
    invoice = ok(t.patch(f"/v1/invoices/{invoice['id']}", {"tax_rate_bps": 1000, "discount": {"kind": "percent", "value": 5000}}))
    eq(totals(invoice), [700, 350, 35, 385], "totals after a change of discount and tax")
    invoice = ok(t.delete(f"/v1/invoices/{invoice['id']}/lines/{invoice['lines'][0]['id']}"))
    eq(totals(invoice), [400, 200, 20, 220], "totals after a line was removed")


# ---------------------------------------------------------- 6. invoice state


@test("state")
def test_finalize_opens_invoice(t):
    draft = priced(t, [(2, 500)], tax_rate_bps=1000)
    invoice = finalize(t, draft["id"])
    check(isinstance(invoice.get("number"), str) and re.fullmatch(r"INV-[0-9]{6,}", invoice["number"]),
          f"number format: {invoice.get('number')!r}")
    eq(invoice, dict(draft, status="open", number=invoice["number"]), "finalized invoice")
    eq([invoice["total"], invoice["amount_due"], invoice["amount_paid"]], [1100, 1100, 0], "amounts")
    eq(get_invoice(t, draft["id"]), invoice, "read back")
    err(t.post("/v1/invoices/inv_unknown/finalize", {}), 404, "not_found")


@test("state")
def test_action_without_body(t):
    draft = priced(t, [(1, 500)])
    invoice = ok(t.call("POST", f"/v1/invoices/{draft['id']}/finalize"))
    eq(invoice["status"], "open", "status after finalize without body")
    eq(ok(t.call("POST", f"/v1/invoices/{draft['id']}/void"))["status"], "void", "status after void without body")


@test("state")
def test_finalize_empty_invoice(t):
    invoice = mk_invoice(t)
    err(t.post(f"/v1/invoices/{invoice['id']}/finalize", {}), 409, "invoice_empty")
    eq(get_invoice(t, invoice["id"]), invoice, "the invoice is still a draft without number")
    line = add_line(t, invoice["id"], 100)["lines"][0]["id"]
    ok(t.delete(f"/v1/invoices/{invoice['id']}/lines/{line}"))
    err(t.post(f"/v1/invoices/{invoice['id']}/finalize", {}), 409, "invoice_empty")


@test("state")
def test_invoice_numbers_are_sequential(t):
    first = priced(t, [(1, 100)])["id"]
    eq(finalize(t, first)["number"], "INV-000001", "first number")
    deleted = priced(t, [(1, 100)])["id"]
    ok(t.delete(f"/v1/invoices/{deleted}"))
    err(t.post(f"/v1/invoices/{mk_invoice(t)['id']}/finalize", {}), 409, "invoice_empty")
    err(t.post(f"/v1/invoices/{first}/finalize", {}), 409, "invoice_not_draft")
    second = priced(t, [(1, 100)], currency="eur")["id"]
    eq(finalize(t, second)["number"], "INV-000002", "second number")
    eq(ok(t.post(f"/v1/invoices/{second}/void", {}))["number"], "INV-000002", "a void invoice keeps its number")
    eq(finalize(t, priced(t, [(1, 100)])["id"])["number"], "INV-000003", "third number")
    eq(get_invoice(t, first)["number"], "INV-000001", "first number did not change")


@test("state")
def test_zero_total_invoice_is_paid_at_finalize(t):
    free = finalize(t, priced(t, [(3, 0)])["id"])
    eq([free["status"], free["total"], free["amount_due"], free["amount_paid"]], ["paid", 0, 0, 0], "free invoice")
    check(isinstance(free["number"], str), "the invoice has a number")
    discounted = finalize(t, priced(t, [(1, 300)], discount={"kind": "fixed", "value": 300}, tax_rate_bps=1900)["id"])
    eq([discounted["status"], discounted["total"]], ["paid", 0], "fully discounted invoice")
    err(t.post("/v1/payments", {"invoice": free["id"], "amount": 1}), 409, "invoice_not_open")


@test("state")
def test_open_invoice_is_locked(t):
    invoice = open_invoice(t, 1000)
    base = f"/v1/invoices/{invoice['id']}"
    line = invoice["lines"][0]["id"]
    err(t.post(f"{base}/lines", {"description": "More", "unit_amount": 5}), 409, "invoice_not_draft")
    err(t.patch(f"{base}/lines/{line}", {"quantity": 2}), 409, "invoice_not_draft")
    err(t.delete(f"{base}/lines/{line}"), 409, "invoice_not_draft")
    err(t.patch(base, {"memo": "late"}), 409, "invoice_not_draft")
    err(t.patch(base, {}), 409, "invoice_not_draft")
    err(t.post(f"{base}/finalize", {}), 409, "invoice_not_draft")
    err(t.delete(base), 409, "invoice_not_draft")
    eq(get_invoice(t, invoice["id"]), invoice, "the invoice did not change")


@test("state")
def test_validation_and_404_before_state_checks(t):
    invoice = open_invoice(t, 1000)
    base = f"/v1/invoices/{invoice['id']}"
    err(t.post(f"{base}/lines", {"description": "More", "unit_amount": 5, "quantity": 0}), 400, "validation_error",
        "quantity")
    err(t.patch(base, {"tax_rate_bps": -1}), 400, "validation_error", "tax_rate_bps")
    err(t.patch(f"{base}/lines/li_unknown", {"quantity": 2}), 404, "not_found")
    err(t.delete(f"{base}/lines/li_unknown"), 404, "not_found")
    err(t.patch(f"{base}/lines/{invoice['lines'][0]['id']}", {"quantity": 0}), 400, "validation_error", "quantity")


@test("state")
def test_void_open_invoice(t):
    invoice = open_invoice(t, 1000)
    void = ok(t.post(f"/v1/invoices/{invoice['id']}/void", {}))
    eq(void, dict(invoice, status="void", amount_due=0), "void invoice")
    eq(get_invoice(t, invoice["id"]), void, "read back")
    err(t.post(f"/v1/invoices/{invoice['id']}/void", {}), 409, "invoice_not_open")
    err(t.post("/v1/payments", {"invoice": invoice["id"], "amount": 100}), 409, "invoice_not_open")


@test("state")
def test_void_rejected(t):
    draft = priced(t, [(1, 100)])["id"]
    err(t.post(f"/v1/invoices/{draft}/void", {}), 409, "invoice_not_open")
    paid = open_invoice(t, 100)["id"]
    pay(t, paid, 100)
    err(t.post(f"/v1/invoices/{paid}/void", {}), 409, "invoice_not_open")
    partly = open_invoice(t, 100)["id"]
    payment = pay(t, partly, 40)["id"]
    err(t.post(f"/v1/invoices/{partly}/void", {}), 409, "invoice_has_payments")
    refund(t, payment)
    err(t.post(f"/v1/invoices/{partly}/void", {}), 409, "invoice_has_payments")
    eq([get_invoice(t, i)["status"] for i in (draft, paid, partly)], ["draft", "paid", "open"], "statuses")
    err(t.post("/v1/invoices/inv_unknown/void", {}), 404, "not_found")


# --------------------------------------------------------------- 7. payments


@test("payments")
def test_partial_payment(t):
    invoice = open_invoice(t, 1000)
    payment = ok(t.post("/v1/payments", {"invoice": invoice["id"], "amount": 400}), 201)
    check(isinstance(payment.get("id"), str) and payment["id"].startswith("pay_"), "id prefix")
    check(is_int(payment.get("created")), "created is an integer")
    expected = {"id": payment["id"], "object": "payment", "invoice": invoice["id"], "customer": invoice["customer"],
                "currency": "usd", "amount": 400, "amount_refunded": 0, "refunded": False, "method": "card",
                "created": payment["created"]}
    eq(payment, expected, "payment")
    eq(ok(t.get(f"/v1/payments/{payment['id']}")), expected, "read back")
    eq(get_invoice(t, invoice["id"]), dict(invoice, amount_paid=400, amount_due=600), "invoice after the payment")
    err(t.get("/v1/payments/pay_unknown"), 404, "not_found")


@test("payments")
def test_payments_reach_total(t):
    invoice = open_invoice(t, 1000)
    pay(t, invoice["id"], 400)
    pay(t, invoice["id"], 350)
    eq(get_invoice(t, invoice["id"])["status"], "open", "status before the last payment")
    pay(t, invoice["id"], 250)
    eq(get_invoice(t, invoice["id"]), dict(invoice, status="paid", amount_paid=1000, amount_due=0), "paid invoice")
    single = open_invoice(t, 700)
    pay(t, single["id"], 700)
    eq(get_invoice(t, single["id"])["status"], "paid", "one payment of the whole amount")


@test("payments")
def test_overpayment_rejected(t):
    invoice = open_invoice(t, 1000)
    err(t.post("/v1/payments", {"invoice": invoice["id"], "amount": 1001}), 409, "amount_too_large")
    pay(t, invoice["id"], 400)
    err(t.post("/v1/payments", {"invoice": invoice["id"], "amount": 601}), 409, "amount_too_large")
    eq(get_invoice(t, invoice["id"]), dict(invoice, amount_paid=400, amount_due=600), "invoice did not change")
    eq(len(list_all(t, "/v1/payments", {"invoice": invoice["id"]})), 1, "number of payments")
    pay(t, invoice["id"], 600)
    eq(get_invoice(t, invoice["id"])["status"], "paid", "exact remainder is accepted")


@test("payments")
def test_payment_requires_open_invoice(t):
    draft = priced(t, [(1, 500)])["id"]
    err(t.post("/v1/payments", {"invoice": draft, "amount": 100}), 409, "invoice_not_open")
    paid = open_invoice(t, 500)["id"]
    pay(t, paid, 500)
    err(t.post("/v1/payments", {"invoice": paid, "amount": 1}), 409, "invoice_not_open")
    void = open_invoice(t, 500)["id"]
    ok(t.post(f"/v1/invoices/{void}/void", {}))
    err(t.post("/v1/payments", {"invoice": void, "amount": 100}), 409, "invoice_not_open")
    err(t.post("/v1/payments", {"invoice": draft, "amount": 100000}), 409, "invoice_not_open")
    eq(len(list_all(t, "/v1/payments")), 1, "the failed requests created no payment")


@test("payments")
def test_payment_validation(t):
    invoice = open_invoice(t, 1000)["id"]
    draft = priced(t, [(1, 500)])["id"]
    good = {"invoice": invoice, "amount": 100}
    cases = [({"amount": 100}, "invoice"), (dict(good, invoice="inv_unknown"), "invoice"), ({"invoice": invoice}, "amount"),
             ({"invoice": "inv_unknown", "amount": 0}, "invoice"), (dict(good, method="paypal"), "method"),
             (dict(good, method=None), "method"), (dict(good, amount=0, method="paypal"), "amount"),
             ({"invoice": draft, "amount": 0}, "amount"), ({"invoice": draft, "amount": 5, "method": "x"}, "method")]
    cases += [(dict(good, amount=value), "amount") for value in (0, -5, "5", 1.5, True, 100000000)]
    for body, param in cases:
        err(t.post("/v1/payments", body), 400, "validation_error", param)
    eq(list_all(t, "/v1/payments"), [], "no payment was created")
    eq(pay(t, invoice, 100, method="bank_transfer")["method"], "bank_transfer", "method")
    eq(pay(t, invoice, 100, method="cash")["method"], "cash", "method")


@test("payments")
def test_payment_list_filters(t):
    alice, bob = mk_customer(t)["id"], mk_customer(t)["id"]
    first, second = open_invoice(t, 1000, alice)["id"], open_invoice(t, 1000, alice)["id"]
    third = open_invoice(t, 1000, bob)["id"]
    p1, p2 = pay(t, first, 100)["id"], pay(t, second, 100)["id"]
    p3, p4 = pay(t, third, 100)["id"], pay(t, first, 100)["id"]
    for q, expected in (({}, [p1, p2, p3, p4]), ({"invoice": first}, [p1, p4]), ({"customer": alice}, [p1, p2, p4]),
                        ({"customer": bob}, [p3]), ({"customer": bob, "invoice": first}, []),
                        ({"invoice": "inv_unknown"}, [])):
        eq(ids(list_all(t, "/v1/payments", q)), expected, f"payments for {q}")


# ---------------------------------------------------------------- 8. refunds


@test("refunds")
def test_partial_refund(t):
    invoice = open_invoice(t, 1000)
    payment = pay(t, invoice["id"], 400)
    created = ok(t.post("/v1/refunds", {"payment": payment["id"], "amount": 150, "reason": "duplicate"}), 201)
    check(isinstance(created.get("id"), str) and created["id"].startswith("re_"), "id prefix")
    check(is_int(created.get("created")), "created is an integer")
    expected = {"id": created["id"], "object": "refund", "payment": payment["id"], "invoice": invoice["id"],
                "customer": invoice["customer"], "currency": "usd", "amount": 150, "reason": "duplicate",
                "created": created["created"]}
    eq(created, expected, "refund")
    eq(ok(t.get(f"/v1/refunds/{created['id']}")), expected, "read back")
    eq(ok(t.get(f"/v1/payments/{payment['id']}")), dict(payment, amount_refunded=150), "payment after the refund")
    eq(get_invoice(t, invoice["id"]), dict(invoice, amount_paid=400, amount_due=600, amount_refunded=150),
       "a refund changes only amount_refunded of the invoice")
    err(t.get("/v1/refunds/re_unknown"), 404, "not_found")


@test("refunds")
def test_refund_default_amount_is_remainder(t):
    invoice = open_invoice(t, 1000)
    payment = pay(t, invoice["id"], 1000)
    refund(t, payment["id"], 300)
    rest = refund(t, payment["id"])
    eq([rest["amount"], rest["reason"]], [700, None], "amount and reason of the default refund")
    eq(ok(t.get(f"/v1/payments/{payment['id']}")), dict(payment, amount_refunded=1000, refunded=True),
       "fully refunded payment")
    eq(get_invoice(t, invoice["id"]), dict(invoice, status="paid", amount_paid=1000, amount_due=0, amount_refunded=1000),
       "the invoice stays paid")
    other = pay(t, open_invoice(t, 500)["id"], 200)
    eq(refund(t, other["id"])["amount"], 200, "default refund of the whole payment")


@test("refunds")
def test_refund_too_large(t):
    payment = pay(t, open_invoice(t, 1000)["id"], 500)
    err(t.post("/v1/refunds", {"payment": payment["id"], "amount": 501}), 409, "amount_too_large")
    refund(t, payment["id"], 200)
    err(t.post("/v1/refunds", {"payment": payment["id"], "amount": 301}), 409, "amount_too_large")
    eq(ok(t.get(f"/v1/payments/{payment['id']}"))["amount_refunded"], 200, "amount_refunded did not change")
    eq(len(list_all(t, "/v1/refunds", {"payment": payment["id"]})), 1, "number of refunds")
    eq(refund(t, payment["id"], 300)["amount"], 300, "exact remainder is accepted")
    eq(ok(t.get(f"/v1/payments/{payment['id']}"))["refunded"], True, "refunded")


@test("refunds")
def test_refund_of_fully_refunded_payment(t):
    payment = pay(t, open_invoice(t, 1000)["id"], 500)
    refund(t, payment["id"], 500)
    err(t.post("/v1/refunds", {"payment": payment["id"]}), 409, "payment_fully_refunded")
    err(t.post("/v1/refunds", {"payment": payment["id"], "amount": 1}), 409, "payment_fully_refunded")
    err(t.post("/v1/refunds", {"payment": payment["id"], "amount": 0}), 400, "validation_error", "amount")
    eq(len(list_all(t, "/v1/refunds")), 1, "number of refunds")


@test("refunds")
def test_refund_validation(t):
    payment = pay(t, open_invoice(t, 1000)["id"], 500)["id"]
    cases = [({}, "payment"), ({"payment": "pay_unknown"}, "payment"), ({"payment": "pay_unknown", "amount": 0}, "payment"),
             ({"payment": payment, "amount": 0}, "amount"), ({"payment": payment, "amount": "5"}, "amount"),
             ({"payment": payment, "amount": None}, "amount"), ({"payment": payment, "reason": "other"}, "reason"),
             ({"payment": payment, "reason": 5}, "reason"), ({"payment": payment, "amount": 0, "reason": "other"}, "amount")]
    for body, param in cases:
        err(t.post("/v1/refunds", body), 400, "validation_error", param)
    eq(list_all(t, "/v1/refunds"), [], "no refund was created")
    eq(refund(t, payment, 100, reason="fraudulent")["reason"], "fraudulent", "reason")
    eq(refund(t, payment, 100, reason="requested_by_customer")["reason"], "requested_by_customer", "reason")
    eq(refund(t, payment, 100, reason=None)["reason"], None, "reason: null")


@test("refunds")
def test_refund_list_filters(t):
    first, second = open_invoice(t, 1000)["id"], open_invoice(t, 1000)["id"]
    p1, p2, p3 = pay(t, first, 300)["id"], pay(t, second, 300)["id"], pay(t, first, 300)["id"]
    r1, r2 = refund(t, p1, 10)["id"], refund(t, p2, 10)["id"]
    r3, r4 = refund(t, p1, 10)["id"], refund(t, p3, 10)["id"]
    for q, expected in (({}, [r1, r2, r3, r4]), ({"payment": p1}, [r1, r3]), ({"invoice": first}, [r1, r3, r4]),
                        ({"invoice": second}, [r2]), ({"invoice": second, "payment": p1}, []),
                        ({"payment": "pay_unknown"}, [])):
        eq(ids(list_all(t, "/v1/refunds", q)), expected, f"refunds for {q}")


# ------------------------------------------------------------ 9. idempotency


@test("idempotency")
def test_idempotent_replay(t):
    body = {"email": "idem@example.com", "name": "Idem"}
    first = t.post("/v1/customers", body, idem="key-1")
    customer = ok(first, 201)
    check("idempotent-replayed" not in first.headers, "the first response is not a replay")
    second = t.post("/v1/customers", body, idem="key-1")
    eq(ok(second, 201), customer, "replayed body")
    eq(second.headers.get("idempotent-replayed"), "true", "Idempotent-Replayed header")
    eq(ids(list_all(t, "/v1/customers")), [customer["id"]], "only one customer exists")
    eq(event_types(t), ["customer.created"], "a replay writes no event")


@test("idempotency")
def test_idempotency_conflict_on_different_body(t):
    product = ok(t.post("/v1/products", {"name": "A"}, idem="key-2"), 201)
    err(t.post("/v1/products", {"name": "B"}, idem="key-2"), 409, "idempotency_conflict")
    err(t.post("/v1/products", {"name": "A", "extra": 1}, idem="key-2"), 409, "idempotency_conflict")
    err(t.post("/v1/products", {}, idem="key-2"), 409, "idempotency_conflict")
    replay = t.post("/v1/products", {"name": "A"}, idem="key-2")
    eq(ok(replay, 201), product, "the record is still the first response")
    eq(replay.headers.get("idempotent-replayed"), "true", "Idempotent-Replayed header")
    eq(ids(list_all(t, "/v1/products")), [product["id"]], "only one product exists")


@test("idempotency")
def test_idempotency_conflict_on_different_path(t):
    product = ok(t.post("/v1/products", {"name": "A"}, idem="key-3"), 201)
    err(t.post("/v1/customers", {"name": "A"}, idem="key-3"), 409, "idempotency_conflict")
    err(t.post("/v1/invoices/inv_unknown/finalize", {"name": "A"}, idem="key-3"), 409, "idempotency_conflict")
    eq(ok(t.post("/v1/products", {"name": "A"}, idem="key-3"), 201), product, "replay on the first path")
    other = ok(t.post("/v1/products", {"name": "A"}, idem="key-4"), 201)
    check(other["id"] != product["id"], "a different key creates a different product")


@test("idempotency")
def test_idempotency_replays_errors(t):
    customer = mk_customer(t, email="taken@example.com")
    body = {"email": "taken@example.com"}
    err(t.post("/v1/customers", body, idem="key-5"), 409, "email_taken")
    ok(t.delete(f"/v1/customers/{customer['id']}"))
    replay = t.post("/v1/customers", body, idem="key-5")
    err(replay, 409, "email_taken")
    eq(replay.headers.get("idempotent-replayed"), "true", "Idempotent-Replayed header on the 409")
    first = t.post("/v1/products", {}, idem="key-6")
    err(first, 400, "validation_error", "name")
    replay = t.post("/v1/products", {}, idem="key-6")
    err(replay, 400, "validation_error", "name")
    eq(replay.headers.get("idempotent-replayed"), "true", "Idempotent-Replayed header on the 400")
    eq(replay.json, first.json, "replayed error body")
    err(t.post("/v1/products", {"name": "Valid"}, idem="key-6"), 409, "idempotency_conflict")
    err(t.post("/v1/invoices/inv_unknown/finalize", {}, idem="key-7"), 404, "not_found")
    replay = t.post("/v1/invoices/inv_unknown/finalize", {}, idem="key-7")
    err(replay, 404, "not_found")
    eq(replay.headers.get("idempotent-replayed"), "true", "Idempotent-Replayed header on the 404")
    ok(t.post("/v1/customers", body), 201)


@test("idempotency")
def test_idempotent_payment_not_applied_twice(t):
    invoice = open_invoice(t, 1000)
    body = {"invoice": invoice["id"], "amount": 400}
    payment = ok(t.post("/v1/payments", body, idem="pay-key"), 201)
    for _ in range(2):
        eq(ok(t.post("/v1/payments", body, idem="pay-key"), 201), payment, "replayed payment")
    eq(get_invoice(t, invoice["id"]), dict(invoice, amount_paid=400, amount_due=600), "the invoice was paid once")
    eq(ids(list_all(t, "/v1/payments")), [payment["id"]], "one payment exists")
    eq(event_types(t, type="payment.created"), ["payment.created"], "one payment event")
    second = ok(t.post("/v1/payments", body), 201)
    check(second["id"] != payment["id"], "without a key there is no deduplication")
    eq(get_invoice(t, invoice["id"])["amount_paid"], 800, "amount_paid after a second real payment")


@test("idempotency")
def test_idempotency_key_length(t):
    err(t.post("/v1/products", {"name": "A"}, idem="k" * 256), 400, "validation_error", "Idempotency-Key")
    err(t.post("/v1/products", {}, idem="k" * 256), 400, "validation_error", "Idempotency-Key")
    eq(list_all(t, "/v1/products"), [], "no product was created")
    product = ok(t.post("/v1/products", {"name": "A"}, idem="k" * 255), 201)
    eq(ok(t.post("/v1/products", {"name": "A"}, idem="k" * 255), 201), product, "replay with a key of 255 characters")


@test("idempotency")
def test_idempotency_body_compared_as_json(t):
    first = t.call("POST", "/v1/products", raw=b'{"name":"A","description":"d"}', idem="json-key")
    product = ok(first, 201)
    second = t.call("POST", "/v1/products", raw=b'{ "description" : "d",\n  "name" : "A" }', idem="json-key")
    eq(ok(second, 201), product, "same JSON value with another key order")
    eq(second.headers.get("idempotent-replayed"), "true", "Idempotent-Replayed header")
    draft = priced(t, [(1, 100)])["id"]
    opened = ok(t.call("POST", f"/v1/invoices/{draft}/finalize", idem="empty-body"))
    replay = t.call("POST", f"/v1/invoices/{draft}/finalize", raw=b"{}", idem="empty-body")
    eq(ok(replay), opened, "no body is equal to {}")
    eq(replay.headers.get("idempotent-replayed"), "true", "Idempotent-Replayed header")


@test("idempotency")
def test_idempotency_only_for_post_with_key(t):
    first = ok(t.post("/v1/products", {"name": "Same"}), 201)
    second = ok(t.post("/v1/products", {"name": "Same"}), 201)
    check(first["id"] != second["id"], "two POSTs without key create two products")
    path = f"/v1/products/{first['id']}"
    eq(ok(t.call("PATCH", path, {"name": "One"}, idem="patch-key"))["name"], "One", "first PATCH with a key")
    resp = t.call("PATCH", path, {"name": "Two"}, idem="patch-key")
    eq(ok(resp)["name"], "Two", "second PATCH with the same key and another body")
    check("idempotent-replayed" not in resp.headers, "PATCH is never a replay")
    ok(t.call("GET", path, idem="patch-key"))
    eq(ok(t.post("/v1/products", {"name": "Three"}, idem="patch-key"), 201)["name"], "Three",
       "the key was not recorded by PATCH or GET")


# ------------------------------------------------------------ 10. pagination


@test("pagination")
def test_list_envelope_and_default_limit(t):
    eq(ok(t.get("/v1/products")), {"object": "list", "data": [], "has_more": False}, "empty list")
    products = [mk_product(t, f"P{i}") for i in range(12)]
    page = ok(t.get("/v1/products"))
    eq(page, {"object": "list", "data": products[:10], "has_more": True}, "default page")
    eq(ok(t.get("/v1/products", {"limit": 12})), {"object": "list", "data": products, "has_more": False},
       "page with all objects")


@test("pagination")
def test_list_cursor_walk(t):
    created = ids([mk_product(t, f"P{i}") for i in range(5)])
    pages, cursor = [], None
    for _ in range(4):
        q = {"limit": 2}
        if cursor:
            q["starting_after"] = cursor
        page = ok(t.get("/v1/products", q))
        pages.append((ids(page["data"]), page["has_more"]))
        if not page["has_more"]:
            break
        cursor = page["data"][-1]["id"]
    eq(pages, [(created[0:2], True), (created[2:4], True), (created[4:5], False)], "pages")
    page = ok(t.get("/v1/products", {"limit": 2, "starting_after": created[2]}))
    eq([ids(page["data"]), page["has_more"]], [created[3:5], False], "last page that is exactly full")
    page = ok(t.get("/v1/products", {"starting_after": created[4]}))
    eq([page["data"], page["has_more"]], [[], False], "page after the last object")


@test("pagination")
def test_list_limit_validation(t):
    created = ids([mk_product(t, f"P{i}") for i in range(3)])
    for value in ("0", "101", "abc", "-1", "1.5"):
        err(t.get("/v1/products", {"limit": value}), 400, "validation_error", "limit")
    err(t.get("/v1/events", {"limit": "0"}), 400, "validation_error", "limit")
    eq(ids(ok(t.get("/v1/products", {"limit": 100}))["data"]), created, "limit=100")
    page = ok(t.get("/v1/products", {"limit": 1}))
    eq([ids(page["data"]), page["has_more"]], [created[:1], True], "limit=1")


@test("pagination")
def test_list_starting_after_validation(t):
    mk_product(t)
    customer = mk_customer(t)["id"]
    err(t.get("/v1/products", {"starting_after": "prod_unknown"}), 400, "validation_error", "starting_after")
    err(t.get("/v1/products", {"starting_after": customer}), 400, "validation_error", "starting_after")
    err(t.get("/v1/products", {"limit": 0, "starting_after": "prod_unknown"}), 400, "validation_error", "limit")
    err(t.get("/v1/products", {"starting_after": "prod_unknown", "active": "maybe"}), 400, "validation_error",
        "starting_after")
    draft = mk_invoice(t, customer)["id"]
    ok(t.delete(f"/v1/invoices/{draft}"))
    err(t.get("/v1/invoices", {"starting_after": draft}), 400, "validation_error", "starting_after")


@test("pagination")
def test_list_filter_with_cursor(t):
    created = ids([mk_product(t, f"P{i}", active=(i % 2 == 0)) for i in range(6)])
    active = [created[0], created[2], created[4]]
    page = ok(t.get("/v1/products", {"active": "true", "limit": 2}))
    eq([ids(page["data"]), page["has_more"]], [active[:2], True], "first page of active products")
    page = ok(t.get("/v1/products", {"active": "true", "limit": 2, "starting_after": active[1]}))
    eq([ids(page["data"]), page["has_more"]], [active[2:], False], "second page of active products")
    page = ok(t.get("/v1/products", {"active": "true", "starting_after": created[1]}))
    eq([ids(page["data"]), page["has_more"]], [active[1:], False], "the cursor does not need to match the filter")
    page = ok(t.get("/v1/products", {"active": "false", "limit": 3}))
    eq([ids(page["data"]), page["has_more"]], [[created[1], created[3], created[5]], False], "inactive products")
    page = ok(t.get("/v1/products", {"active": "false", "limit": 2}))
    eq([ids(page["data"]), page["has_more"]], [[created[1], created[3]], True], "has_more counts only matches")


@test("pagination")
def test_list_boolean_filter_validation(t):
    mk_product(t)
    for value in ("yes", "1", "True"):
        err(t.get("/v1/products", {"active": value}), 400, "validation_error", "active")
    err(t.get("/v1/customers", {"include_deleted": "1"}), 400, "validation_error", "include_deleted")
    err(t.get("/v1/prices", {"active": "no"}), 400, "validation_error", "active")
    eq(len(ok(t.get("/v1/products", {"active": "true", "unknown_parameter": "x"}))["data"]), 1,
       "unknown query parameters are ignored")


@test("pagination")
def test_customer_list(t):
    a, b, c, d = (mk_customer(t, email=f"{name}@example.com")["id"] for name in "abcd")
    ok(t.delete(f"/v1/customers/{b}"))
    eq(ids(list_all(t, "/v1/customers")), [a, c, d], "deleted customers are not listed")
    page = ok(t.get("/v1/customers", {"starting_after": b, "limit": 1}))
    eq([ids(page["data"]), page["has_more"]], [[c], True], "a deleted customer is a valid cursor")
    page = ok(t.get("/v1/customers", {"include_deleted": "true", "limit": 2}))
    eq([ids(page["data"]), page["has_more"]], [[a, b], True], "include_deleted=true")
    eq(ids(list_all(t, "/v1/customers", {"include_deleted": "false"})), [a, c, d], "include_deleted=false")
    eq(ids(list_all(t, "/v1/customers", {"email": "C@Example.com"})), [c], "email filter")
    eq(ids(list_all(t, "/v1/customers", {"email": "b@example.com"})), [], "email filter and a deleted customer")
    eq(ids(list_all(t, "/v1/customers", {"email": "b@example.com", "include_deleted": "true"})), [b],
       "email filter with include_deleted")


# ---------------------------------------------------------------- 11. events


@test("events")
def test_event_shape(t):
    customer = mk_customer(t, name="Eve")
    events = list_all(t, "/v1/events")
    eq(len(events), 1, "number of events")
    event = events[0]
    check(isinstance(event.get("id"), str) and event["id"].startswith("evt_"), "id prefix")
    check(is_int(event.get("created")), "created is an integer")
    eq(event, {"id": event["id"], "object": "event", "type": "customer.created", "resource": customer["id"],
               "data": customer, "created": event["created"]}, "event")
    eq(ok(t.get(f"/v1/events/{event['id']}")), event, "event by id")
    err(t.get("/v1/events/evt_unknown"), 404, "not_found")


@test("events")
def test_customer_events_with_snapshots(t):
    customer = mk_customer(t, name="First")
    path = f"/v1/customers/{customer['id']}"
    ok(t.patch(path, {"name": "Second"}))
    ok(t.patch(path, {}))
    ok(t.delete(path))
    events = list_all(t, "/v1/events", {"resource": customer["id"]})
    eq([e["type"] for e in events], ["customer.created", "customer.updated", "customer.updated", "customer.deleted"],
       "event types")
    eq([(e["data"]["name"], e["data"]["deleted"]) for e in events],
       [("First", False), ("Second", False), ("Second", False), ("Second", True)], "data is a snapshot")
    eq(events[3]["data"], dict(customer, name="Second", deleted=True), "data of customer.deleted")
    check(all(a["created"] <= b["created"] for a, b in zip(events, events[1:])), "created never decreases")
    eq(len(set(ids(events))), 4, "event ids are unique")


@test("events")
def test_invoice_lifecycle_events(t):
    invoice = mk_invoice(t)
    base = f"/v1/invoices/{invoice['id']}"
    with_line = add_line(t, invoice["id"], 500, 2)
    ok(t.patch(f"{base}/lines/{with_line['lines'][0]['id']}", {"quantity": 1}))
    with_second = add_line(t, invoice["id"], 500)
    ok(t.delete(f"{base}/lines/{with_second['lines'][1]['id']}"))
    ok(t.patch(base, {"memo": "note"}))
    opened = finalize(t, invoice["id"])
    pay(t, invoice["id"], 200)
    pay(t, invoice["id"], 300)
    events = list_all(t, "/v1/events", {"resource": invoice["id"]})
    eq([e["type"] for e in events], ["invoice.created"] + ["invoice.updated"] * 5 + ["invoice.finalized", "invoice.paid"],
       "event types")
    eq(events[0]["data"], invoice, "data of invoice.created")
    eq(events[1]["data"], with_line, "data of the first invoice.updated")
    eq(events[6]["data"], opened, "data of invoice.finalized")
    eq(events[7]["data"], dict(opened, status="paid", amount_paid=500, amount_due=0), "data of invoice.paid")


@test("events")
def test_payment_and_refund_events(t):
    invoice = open_invoice(t, 1000)
    payment = pay(t, invoice["id"], 1000)
    first = refund(t, payment["id"], 400)
    eq(event_types(t, resource=payment["id"]), ["payment.created"], "a partial refund writes no payment event")
    second = refund(t, payment["id"])
    events = list_all(t, "/v1/events")
    tail = [(e["type"], e["resource"]) for e in events[-5:]]
    eq(tail, [("payment.created", payment["id"]), ("invoice.paid", invoice["id"]), ("refund.created", first["id"]),
              ("refund.created", second["id"]), ("payment.refunded", payment["id"])], "the last five events")
    eq(events[-5]["data"], payment, "data of payment.created")
    eq(events[-3]["data"], first, "data of refund.created")
    eq(events[-1]["data"], dict(payment, amount_refunded=1000, refunded=True), "data of payment.refunded")


@test("events")
def test_events_type_filter(t):
    first, second = mk_customer(t)["id"], mk_customer(t)["id"]
    product = mk_product(t)["id"]
    ok(t.patch(f"/v1/customers/{first}", {"name": "N"}))
    mk_price(t, product)
    eq([e["resource"] for e in list_all(t, "/v1/events", {"type": "customer.created"})], [first, second],
       "customer.created events")
    eq(event_types(t, type="product.created"), ["product.created"], "product.created events")
    eq(event_types(t, type="price.created"), ["price.created"], "price.created events")
    eq(event_types(t, type="customer"), [], "the type filter is an exact match")
    eq(event_types(t, type="customer.updated", resource=first), ["customer.updated"], "type and resource")
    eq(event_types(t, type="customer.updated", resource=second), [], "type and resource without match")
    eq(event_types(t), ["customer.created", "customer.created", "product.created", "customer.updated", "price.created"],
       "all events, oldest first")
    page = ok(t.get("/v1/events", {"limit": 2}))
    eq([[e["type"] for e in page["data"]], page["has_more"]], [["customer.created", "customer.created"], True],
       "first page of events")


@test("events")
def test_failed_requests_write_no_events(t):
    customer = mk_customer(t, email="one@example.com")["id"]
    invoice = mk_invoice(t, customer)["id"]
    err(t.post("/v1/customers", {"email": "one@example.com"}), 409, "email_taken")
    err(t.post("/v1/customers", {}), 400, "validation_error")
    err(t.patch("/v1/customers/cus_unknown", {"name": "X"}), 404, "not_found")
    err(t.delete(f"/v1/customers/{customer}"), 409, "customer_has_unsettled_invoices")
    err(t.post(f"/v1/invoices/{invoice}/finalize", {}), 409, "invoice_empty")
    err(t.post(f"/v1/invoices/{invoice}/void", {}), 409, "invoice_not_open")
    err(t.post("/v1/payments", {"invoice": invoice, "amount": 5}), 409, "invoice_not_open")
    err(t.call("POST", "/v1/products", raw=b"{"), 400, "invalid_json")
    ok(t.get(f"/v1/customers/{customer}"))
    ok(t.get("/v1/invoices"))
    eq(event_types(t), ["customer.created", "invoice.created"], "only the two successful requests wrote events")


@test("events")
def test_product_archive_events(t):
    product = mk_product(t)["id"]
    first = mk_price(t, product, 100)["id"]
    second = mk_price(t, product, 200, active=False)["id"]
    third = mk_price(t, product, 300)["id"]
    mk_price(t, mk_product(t, "Other")["id"], 400)
    before = len(list_all(t, "/v1/events"))
    ok(t.patch(f"/v1/products/{product}", {"active": False}))
    events = list_all(t, "/v1/events")[before:]
    eq([(e["type"], e["resource"]) for e in events],
       [("product.updated", product), ("price.updated", first), ("price.updated", third)], "events of the archive")
    eq([e["data"]["active"] for e in events], [False, False, False], "data shows the inactive objects")
    ok(t.patch(f"/v1/products/{product}", {"active": True}))
    ok(t.patch(f"/v1/prices/{second}", {"active": True}))
    eq([(e["type"], e["resource"]) for e in list_all(t, "/v1/events")[before + 3:]],
       [("product.updated", product), ("price.updated", second)], "events after the archive")


@test("events")
def test_invoice_delete_void_and_free_events(t):
    draft = priced(t, [(1, 100)])["id"]
    ok(t.delete(f"/v1/invoices/{draft}"))
    events = list_all(t, "/v1/events", {"resource": draft})
    eq([e["type"] for e in events], ["invoice.created", "invoice.updated", "invoice.deleted"], "events of the deleted invoice")
    eq(events[2]["data"], {"id": draft, "object": "invoice", "deleted": True}, "data of invoice.deleted")
    opened = open_invoice(t, 100)
    ok(t.post(f"/v1/invoices/{opened['id']}/void", {}))
    events = list_all(t, "/v1/events", {"resource": opened["id"]})
    eq([e["type"] for e in events], ["invoice.created", "invoice.updated", "invoice.finalized", "invoice.voided"],
       "events of the void invoice")
    eq(events[3]["data"], dict(opened, status="void", amount_due=0), "data of invoice.voided")
    free = finalize(t, priced(t, [(1, 0)])["id"])
    eq(event_types(t, resource=free["id"]), ["invoice.created", "invoice.updated", "invoice.finalized", "invoice.paid"],
       "events of an invoice with total 0")


# --------------------------------------------------------------- 12. reports


def revenue_fixture(t):
    alice, bob = mk_customer(t)["id"], mk_customer(t)["id"]
    dollars = open_invoice(t, 1000, alice)["id"]
    pay(t, dollars, 400)
    pay(t, dollars, 600)
    euros = open_invoice(t, 5000, alice, "eur")["id"]
    euro_payment = pay(t, euros, 2000)
    refund(t, euro_payment["id"], 500)
    pounds = open_invoice(t, 300, bob, "gbp")["id"]
    pound_payment = pay(t, pounds, 300)
    refund(t, pound_payment["id"])
    pay(t, open_invoice(t, 250, bob)["id"], 250)
    mk_invoice(t, bob, "chf")
    return alice, bob, euro_payment


def row(currency, paid, refunded, count):
    return {"currency": currency, "paid": paid, "refunded": refunded, "net": paid - refunded, "payment_count": count}


@test("reports")
def test_revenue_report(t):
    eq(ok(t.get("/v1/reports/revenue")), {"object": "revenue_report", "currencies": []}, "empty report")
    revenue_fixture(t)
    expected = {"object": "revenue_report", "currencies": [row("eur", 2000, 500, 1), row("gbp", 300, 300, 1),
                                                           row("usd", 1250, 0, 3)]}
    eq(ok(t.get("/v1/reports/revenue")), expected, "report for each currency")
    eq(ok(t.get("/v1/reports/revenue", {"from": 0, "to": FAR_FUTURE})), expected, "report with a wide range")


@test("reports")
def test_revenue_report_filters(t):
    alice, bob, payment = revenue_fixture(t)
    eq(ok(t.get("/v1/reports/revenue", {"customer": alice}))["currencies"], [row("eur", 2000, 500, 1), row("usd", 1000, 0, 2)],
       "report for the first customer")
    eq(ok(t.get("/v1/reports/revenue", {"customer": bob}))["currencies"], [row("gbp", 300, 300, 1), row("usd", 250, 0, 1)],
       "report for the second customer")
    eq(ok(t.get("/v1/reports/revenue", {"customer": "cus_unknown"}))["currencies"], [], "unknown customer")
    created = payment["created"]
    eq(ok(t.get("/v1/reports/revenue", {"from": created + 5000}))["currencies"], [], "range after all payments")
    eq(ok(t.get("/v1/reports/revenue", {"to": created - 5000}))["currencies"], [], "range before all payments")
    eq(ok(t.get("/v1/reports/revenue", {"from": created - 5000, "to": created + 5000, "customer": bob}))["currencies"],
       [row("gbp", 300, 300, 1), row("usd", 250, 0, 1)], "range around the payments, with customer")


@test("reports")
def test_revenue_report_validation(t):
    for q, param in (({"from": "abc"}, "from"), ({"to": "-5"}, "to"), ({"from": "abc", "to": "xyz"}, "from"),
                     ({"from": "1.5"}, "from"), ({"from": "10", "to": "5"}, "to"), ({"from": "10", "to": "x"}, "to")):
        err(t.get("/v1/reports/revenue", q), 400, "validation_error", param)
    eq(ok(t.get("/v1/reports/revenue", {"from": "5", "to": "5"})), {"object": "revenue_report", "currencies": []},
       "from equal to to is valid")


@test("reports")
def test_customer_balance(t):
    customer = mk_customer(t)["id"]
    path = f"/v1/customers/{customer}/balance"
    eq(ok(t.get(path)), {"object": "balance", "customer": customer, "currencies": []}, "balance without invoices")
    pay(t, open_invoice(t, 1000, customer)["id"], 400)
    settled = pay(t, open_invoice(t, 2000, customer)["id"], 2000)
    refund(t, settled["id"], 500)
    open_invoice(t, 700, customer, "eur")
    add_line(t, mk_invoice(t, customer)["id"], 9999)
    ok(t.post(f"/v1/invoices/{open_invoice(t, 5000, customer)['id']}/void", {}))
    pay(t, open_invoice(t, 4000)["id"], 100)
    expected = [{"currency": "eur", "invoiced": 700, "paid": 0, "refunded": 0, "outstanding": 700},
                {"currency": "usd", "invoiced": 3000, "paid": 2400, "refunded": 500, "outstanding": 600}]
    eq(ok(t.get(path)), {"object": "balance", "customer": customer, "currencies": expected}, "balance")
    err(t.get("/v1/customers/cus_unknown/balance"), 404, "not_found")
    gone = mk_customer(t)["id"]
    pay(t, open_invoice(t, 800, gone)["id"], 800)
    ok(t.delete(f"/v1/customers/{gone}"))
    eq(ok(t.get(f"/v1/customers/{gone}/balance"))["currencies"],
       [{"currency": "usd", "invoiced": 800, "paid": 800, "refunded": 0, "outstanding": 0}], "balance of a deleted customer")


# ----------------------------------------------------------- 13. persistence


@test("persistence")
def test_restart_keeps_customers(t):
    first = mk_customer(t, email="first@example.com", name="First", metadata={"k": "v"})
    second = mk_customer(t, email="second@example.com")
    third = mk_customer(t, email="third@example.com")
    ok(t.delete(f"/v1/customers/{second['id']}"))
    t.restart()
    eq(ok(t.get(f"/v1/customers/{first['id']}")), first, "customer after restart")
    eq(ok(t.get(f"/v1/customers/{second['id']}")), dict(second, deleted=True), "deleted customer after restart")
    eq(list_all(t, "/v1/customers"), [first, third], "list after restart")
    err(t.post("/v1/customers", {"email": "FIRST@example.com"}), 409, "email_taken")
    fourth = ok(t.post("/v1/customers", {"email": "second@example.com"}), 201)
    check(fourth["id"] not in (first["id"], second["id"], third["id"]), "new ids are different from old ids")
    eq(ids(list_all(t, "/v1/customers", {"include_deleted": "true"})),
       [first["id"], second["id"], third["id"], fourth["id"]], "order after restart")


@test("persistence")
def test_restart_keeps_catalog_and_invoices(t):
    product = mk_product(t, "Gadget")
    price = mk_price(t, product["id"], 1500)
    archived = mk_product(t, "Old")
    old_price = mk_price(t, archived["id"], 100)
    ok(t.patch(f"/v1/products/{archived['id']}", {"active": False}))
    draft = mk_invoice(t, tax_rate_bps=1900, discount={"kind": "percent", "value": 1000}, memo="keep")
    ok(t.post(f"/v1/invoices/{draft['id']}/lines", {"price": price["id"], "quantity": 3}), 201)
    draft = add_line(t, draft["id"], 250, 2, "Extra")
    opened = open_invoice(t, 1000)
    pay(t, opened["id"], 400)
    opened = get_invoice(t, opened["id"])
    t.restart()
    eq(ok(t.get(f"/v1/products/{product['id']}")), product, "product after restart")
    eq(ok(t.get(f"/v1/prices/{price['id']}")), price, "price after restart")
    eq(ok(t.get(f"/v1/prices/{old_price['id']}")), dict(old_price, active=False), "inactive price after restart")
    eq(ids(list_all(t, "/v1/products")), [product["id"], archived["id"]], "product order after restart")
    eq(get_invoice(t, draft["id"]), draft, "draft invoice after restart")
    eq(get_invoice(t, opened["id"]), opened, "open invoice after restart")
    eq(totals(finalize(t, draft["id"])), [5000, 500, 855, 5355], "totals after restart")
    err(t.post("/v1/payments", {"invoice": opened["id"], "amount": 601}), 409, "amount_too_large")
    pay(t, opened["id"], 600)
    eq(get_invoice(t, opened["id"])["status"], "paid", "the invoice can be paid after restart")


@test("persistence")
def test_restart_continues_invoice_numbers(t):
    eq(finalize(t, priced(t, [(1, 100)])["id"])["number"], "INV-000001", "first number")
    t.restart()
    eq(finalize(t, priced(t, [(1, 100)])["id"])["number"], "INV-000002", "number after one restart")
    t.restart()
    eq(finalize(t, priced(t, [(1, 100)])["id"])["number"], "INV-000003", "number after two restarts")
    eq([i["number"] for i in list_all(t, "/v1/invoices")], ["INV-000001", "INV-000002", "INV-000003"], "all numbers")


@test("persistence")
def test_restart_keeps_events(t):
    customer = mk_customer(t)
    invoice = open_invoice(t, 1000, customer["id"])
    payment = pay(t, invoice["id"], 1000)
    refund(t, payment["id"])
    before = list_all(t, "/v1/events")
    eq([e["type"] for e in before], ["customer.created", "invoice.created", "invoice.updated", "invoice.finalized",
                                     "payment.created", "invoice.paid", "refund.created", "payment.refunded"],
       "events before restart")
    t.restart()
    eq(list_all(t, "/v1/events"), before, "events after restart")
    product = mk_product(t)
    after = list_all(t, "/v1/events")
    eq(after[:-1], before, "old events did not change")
    eq([after[-1]["type"], after[-1]["resource"]], ["product.created", product["id"]], "the new event is the last")
    check(after[-1]["id"] not in ids(before), "the new event has a new id")
    eq(ok(t.get("/v1/events", {"limit": 3, "starting_after": before[2]["id"]}))["data"], before[3:6],
       "pagination after restart")


@test("persistence")
def test_restart_keeps_idempotency_records(t):
    body = {"email": "idem@example.com"}
    customer = ok(t.post("/v1/customers", body, idem="restart-key"), 201)
    invoice = open_invoice(t, 1000, customer["id"])
    payment = ok(t.post("/v1/payments", {"invoice": invoice["id"], "amount": 300}, idem="restart-pay"), 201)
    t.restart()
    replay = t.post("/v1/customers", body, idem="restart-key")
    eq(ok(replay, 201), customer, "replay after restart")
    eq(replay.headers.get("idempotent-replayed"), "true", "Idempotent-Replayed header")
    err(t.post("/v1/customers", {"email": "other@example.com"}, idem="restart-key"), 409, "idempotency_conflict")
    eq(ok(t.post("/v1/payments", {"invoice": invoice["id"], "amount": 300}, idem="restart-pay"), 201), payment,
       "payment replay after restart")
    eq(get_invoice(t, invoice["id"])["amount_paid"], 300, "the payment was applied once")
    eq(len(list_all(t, "/v1/customers")), 1, "one customer exists")


@test("persistence")
def test_restart_keeps_payments_and_refunds(t):
    customer = mk_customer(t)["id"]
    invoice = open_invoice(t, 1000, customer)
    payment = pay(t, invoice["id"], 600, method="cash")
    partial = refund(t, payment["id"], 200, reason="duplicate")
    payment = ok(t.get(f"/v1/payments/{payment['id']}"))
    balance = ok(t.get(f"/v1/customers/{customer}/balance"))
    report = ok(t.get("/v1/reports/revenue"))
    t.restart()
    eq(ok(t.get(f"/v1/payments/{payment['id']}")), payment, "payment after restart")
    eq(ok(t.get(f"/v1/refunds/{partial['id']}")), partial, "refund after restart")
    eq(list_all(t, "/v1/refunds", {"payment": payment["id"]}), [partial], "refund list after restart")
    eq(ok(t.get(f"/v1/customers/{customer}/balance")), balance, "balance after restart")
    eq(ok(t.get("/v1/reports/revenue")), report, "report after restart")
    eq(get_invoice(t, invoice["id"]), dict(invoice, amount_paid=600, amount_due=400, amount_refunded=200),
       "invoice after restart")
    err(t.post("/v1/refunds", {"payment": payment["id"], "amount": 401}), 409, "amount_too_large")
    rest = refund(t, payment["id"])
    eq(rest["amount"], 400, "default refund after restart")
    check(rest["id"] != partial["id"], "the new refund has a new id")


# -------------------------------------------------------------------- runner


def run_one(harness, func, env):
    data_dir = tempfile.mkdtemp(prefix="tallyd-test-")
    try:
        harness.start(data_dir, env)
        func(T(harness, data_dir))
        return None
    except Fail as failure:
        return str(failure)
    except Exception as failure:  # a broken response shape (KeyError, TypeError) is a failed test
        return f"{type(failure).__name__}: {failure}"
    finally:
        harness.stop()
        shutil.rmtree(data_dir, ignore_errors=True)


def terminated(*_):
    raise RuntimeError("the runner got SIGTERM")


def main(argv):
    work_dir = os.path.abspath(argv[1]) if len(argv) > 1 else os.getcwd()
    only = set(argv[2:])
    harness = Harness(work_dir)
    signal.signal(signal.SIGTERM, terminated)
    started = time.monotonic()
    failed, areas = [], {}
    for area, func, env in TESTS:
        name = func.__name__
        if only and name not in only:
            continue
        if time.monotonic() - started > GLOBAL_BUDGET:
            reason = "the time budget of the run is used up"
        else:
            reason = run_one(harness, func, env)
        counts = areas.setdefault(area, [0, 0])
        counts[1] += 1
        if reason is None:
            counts[0] += 1
        else:
            failed.append(name)
            print(f"FAIL {name}: {reason}", file=sys.stderr)
    total = sum(count for _, count in areas.values())
    summary = ", ".join(f"{area} {good}/{count}" for area, (good, count) in areas.items())
    print(f"{summary}; {time.monotonic() - started:.1f} s", file=sys.stderr)
    print(json.dumps({"passed": total - len(failed), "total": total, "failed": failed}), flush=True)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv))
    except SystemExit:
        raise
    except BaseException as crash:  # the JSON line must always be there
        names = [func.__name__ for _, func, _ in TESTS]
        print(f"runner crashed: {type(crash).__name__}: {crash}", file=sys.stderr)
        print(json.dumps({"passed": 0, "total": len(names), "failed": names}), flush=True)
        sys.exit(0)
