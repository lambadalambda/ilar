#!/usr/bin/env python3
"""tallyd reference implementation. See ../SPEC.md.

One process, one JSON state file. The request path is:
handler -> App.handle (auth, route, body, idempotency) -> endpoint method.
Endpoint methods validate first, then check state, then mutate, so a
raised ApiError never leaves a half-applied change behind.
"""
import argparse
import json
import os
import re
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qsl, urlsplit

DEFAULT_KEY = "sk_test_tallyd"
MAX_AMOUNT = 99_999_999
MISSING = object()
CURRENCY_RE = re.compile(r"[a-z]{3}")
DIGITS_RE = re.compile(r"[0-9]+")
INVOICE_STATUSES = ("draft", "open", "paid", "void")
PAYMENT_METHODS = ("card", "bank_transfer", "cash")
REFUND_REASONS = ("duplicate", "fraudulent", "requested_by_customer")
TABLES = ("customers", "products", "prices", "invoices", "payments", "refunds", "events")


class ApiError(Exception):
    def __init__(self, status, code, message, param=None):
        super().__init__(message)
        self.status = status
        self.body = {"error": {"code": code, "message": message, "param": param}}


def invalid(param, message=None):
    return ApiError(400, "validation_error", message or f"{param} is invalid", param)


def conflict(code, message):
    return ApiError(409, code, message)


def not_found(what="resource"):
    return ApiError(404, "not_found", f"{what} not found")


# ---------------------------------------------------------------- validation


def is_int(value):
    return isinstance(value, int) and not isinstance(value, bool)


def f_str(body, name, lo, hi, *, required=False, nullable=False):
    value = body.get(name, MISSING)
    if value is MISSING:
        if required:
            raise invalid(name, f"{name} is required")
        return MISSING
    if value is None and nullable:
        return None
    if not isinstance(value, str) or not lo <= len(value) <= hi:
        raise invalid(name, f"{name} must be a string of {lo} to {hi} characters")
    return value


def f_int(body, name, lo, hi, *, required=False):
    value = body.get(name, MISSING)
    if value is MISSING:
        if required:
            raise invalid(name, f"{name} is required")
        return MISSING
    if not is_int(value) or not lo <= value <= hi:
        raise invalid(name, f"{name} must be an integer from {lo} to {hi}")
    return value


def f_bool(body, name):
    value = body.get(name, MISSING)
    if value is not MISSING and not isinstance(value, bool):
        raise invalid(name, f"{name} must be a boolean")
    return value


def f_enum(body, name, choices, *, nullable=False):
    value = body.get(name, MISSING)
    if value is MISSING or (value is None and nullable):
        return value
    if not isinstance(value, str) or value not in choices:
        raise invalid(name, f"{name} must be one of {', '.join(choices)}")
    return value


def f_currency(body, name):
    value = body.get(name, MISSING)
    if value is MISSING:
        raise invalid(name, f"{name} is required")
    if not isinstance(value, str) or not CURRENCY_RE.fullmatch(value):
        raise invalid(name, f"{name} must be three lower-case letters")
    return value


def f_ref(body, name, table):
    value = body.get(name, MISSING)
    if value is MISSING:
        raise invalid(name, f"{name} is required")
    if not isinstance(value, str) or value not in table:
        raise invalid(name, f"{name} does not exist")
    return value


def f_immutable(body, name):
    if name in body:
        raise invalid(name, f"{name} cannot be changed")


def f_email(body, *, required):
    value = body.get("email", MISSING)
    if value is MISSING:
        if required:
            raise invalid("email", "email is required")
        return MISSING
    ok = isinstance(value, str) and 3 <= len(value) <= 254 and value.count("@") == 1
    if ok:
        local, domain = value.split("@")
        ok = bool(local) and bool(domain) and not any(ch.isspace() for ch in value)
    if not ok:
        raise invalid("email", "email is not a valid address")
    return value.lower()


def f_metadata(body):
    value = body.get("metadata", MISSING)
    if value is MISSING:
        return MISSING
    ok = isinstance(value, dict) and len(value) <= 10
    ok = ok and all(1 <= len(k) <= 40 for k in value)
    ok = ok and all(isinstance(v, str) and len(v) <= 200 for v in value.values())
    if not ok:
        raise invalid("metadata", "metadata must map at most 10 short keys to strings")
    return dict(value)


def f_discount(body):
    value = body.get("discount", MISSING)
    if value is MISSING or value is None:
        return value
    if isinstance(value, dict):
        kind, amount = value.get("kind"), value.get("value")
        limit = {"percent": 10000, "fixed": MAX_AMOUNT}.get(kind) if isinstance(kind, str) else None
        if limit is not None and is_int(amount) and 1 <= amount <= limit:
            return {"kind": kind, "value": amount}
    raise invalid("discount", "discount must be null or {kind, value}")


def q_int(query, name, lo=0, hi=None):
    value = query.get(name)
    if value is None:
        return None
    if not DIGITS_RE.fullmatch(value):
        raise invalid(name, f"{name} must be decimal digits")
    number = int(value)
    if number < lo or (hi is not None and number > hi):
        raise invalid(name, f"{name} is out of range")
    return number


def q_bool(query, name):
    value = query.get(name)
    if value is None:
        return None
    if value not in ("true", "false"):
        raise invalid(name, f"{name} must be true or false")
    return value == "true"


def pick(value, default):
    return default if value is MISSING else value


def half_up(numerator, denominator=10000):
    return (2 * numerator + denominator) // (2 * denominator)


def frozen(value):
    """A deep copy, so stored events and idempotency records do not follow later changes."""
    return json.loads(json.dumps(value))


# --------------------------------------------------------------------- store


class Store:
    """The whole state as one dict, written atomically after each change."""

    def __init__(self, data_dir):
        os.makedirs(data_dir, exist_ok=True)
        self.path = os.path.join(data_dir, "state.json")
        if os.path.exists(self.path):
            with open(self.path, encoding="utf-8") as handle:
                self.state = json.load(handle)
        else:
            self.state = {name: {} for name in TABLES}
            self.state.update({"idempotency": {}, "next_id": 1, "invoice_counter": 0, "clock": 0})

    def save(self):
        tmp = self.path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as handle:
            json.dump(self.state, handle)
        os.replace(tmp, self.path)


# ----------------------------------------------------------------------- app


class App:
    def __init__(self, store, keys):
        self.store = store
        self.s = store.state
        self.keys = keys
        self.pending = []
        ident = r"([^/]+)"
        routes = [
            (r"/v1/customers", {"POST": self.customer_create, "GET": self.customer_list}),
            (rf"/v1/customers/{ident}", {"GET": self.customer_get, "PATCH": self.customer_update,
                                         "DELETE": self.customer_delete}),
            (rf"/v1/customers/{ident}/balance", {"GET": self.customer_balance}),
            (r"/v1/products", {"POST": self.product_create, "GET": self.product_list}),
            (rf"/v1/products/{ident}", {"GET": self.product_get, "PATCH": self.product_update}),
            (r"/v1/prices", {"POST": self.price_create, "GET": self.price_list}),
            (rf"/v1/prices/{ident}", {"GET": self.price_get, "PATCH": self.price_update}),
            (r"/v1/invoices", {"POST": self.invoice_create, "GET": self.invoice_list}),
            (rf"/v1/invoices/{ident}", {"GET": self.invoice_get, "PATCH": self.invoice_update,
                                        "DELETE": self.invoice_delete}),
            (rf"/v1/invoices/{ident}/finalize", {"POST": self.invoice_finalize}),
            (rf"/v1/invoices/{ident}/void", {"POST": self.invoice_void}),
            (rf"/v1/invoices/{ident}/lines", {"POST": self.line_create}),
            (rf"/v1/invoices/{ident}/lines/{ident}", {"PATCH": self.line_update, "DELETE": self.line_delete}),
            (r"/v1/payments", {"POST": self.payment_create, "GET": self.payment_list}),
            (rf"/v1/payments/{ident}", {"GET": self.payment_get}),
            (r"/v1/refunds", {"POST": self.refund_create, "GET": self.refund_list}),
            (rf"/v1/refunds/{ident}", {"GET": self.refund_get}),
            (r"/v1/events", {"GET": self.event_list}),
            (rf"/v1/events/{ident}", {"GET": self.event_get}),
            (r"/v1/reports/revenue", {"GET": self.revenue_report}),
        ]
        self.routes = [(re.compile(pattern), methods) for pattern, methods in routes]

    # ------------------------------------------------------------ dispatch

    def handle(self, method, target, headers, raw):
        """Returns (status, body, extra_headers). `headers` has lower-case names."""
        try:
            return self.dispatch(method, target, headers, raw)
        except ApiError as err:
            return err.status, err.body, {}

    def dispatch(self, method, target, headers, raw):
        parts = urlsplit(target)
        path = parts.path
        if path == "/health" and method == "GET":
            return 200, {"status": "ok"}, {}
        self.authenticate(headers.get("authorization"))
        handler, args = self.resolve(method, path)
        query = dict(parse_qsl(parts.query, keep_blank_values=True))
        if method == "GET":
            return 200, handler(*args, query), {}
        body = self.parse_body(raw) if method in ("POST", "PATCH") else {}
        key = headers.get("idempotency-key") if method == "POST" else None
        if key is not None:
            replay = self.idempotency_lookup(key, path, body)
            if replay:
                return replay
        status, response = self.run(method, handler, args, body)
        if key is not None:
            self.s["idempotency"][key] = {"path": path, "body": body, "status": status, "response": response}
        self.store.save()
        return status, response, {}

    def authenticate(self, header):
        scheme, _, key = (header or "").partition(" ")
        if scheme != "Bearer" or key not in self.keys:
            raise ApiError(401, "unauthorized", "missing or invalid API key")

    def resolve(self, method, path):
        for pattern, methods in self.routes:
            match = pattern.fullmatch(path)
            if match:
                if method not in methods:
                    raise ApiError(405, "method_not_allowed", f"{method} is not allowed on {path}")
                return methods[method], match.groups()
        raise not_found("route")

    @staticmethod
    def parse_body(raw):
        if not raw:
            return {}
        try:
            body = json.loads(raw.decode("utf-8"))
        except ValueError:
            body = None
        if not isinstance(body, dict):
            raise ApiError(400, "invalid_json", "the body must be a JSON object")
        return body

    def idempotency_lookup(self, key, path, body):
        if not 1 <= len(key) <= 255:
            raise invalid("Idempotency-Key", "Idempotency-Key must have 1 to 255 characters")
        record = self.s["idempotency"].get(key)
        if record is None:
            return None
        if record["path"] != path or record["body"] != body:
            raise conflict("idempotency_conflict", "this key was used with a different request")
        return record["status"], record["response"], {"Idempotent-Replayed": "true"}

    def run(self, method, handler, args, body):
        """Runs a mutating endpoint. Events are written only on success."""
        self.pending = []
        try:
            result = handler(*args, body)
        except ApiError as err:
            return err.status, err.body
        status, response = result if isinstance(result, tuple) else (200, result)
        for event_type, resource, snapshot in self.pending:
            event = {"id": self.new_id("evt"), "object": "event", "type": event_type, "resource": resource,
                     "data": frozen(snapshot()), "created": self.now()}
            self.s["events"][event["id"]] = event
        return status, frozen(response)

    # ------------------------------------------------------------- helpers

    def new_id(self, prefix):
        number = self.s["next_id"]
        self.s["next_id"] = number + 1
        return f"{prefix}_{number:08d}"

    def now(self):
        self.s["clock"] = max(self.s["clock"], int(time.time()))
        return self.s["clock"]

    def emit(self, event_type, resource, snapshot):
        """Queues an event. `snapshot` runs at the end of the request."""
        self.pending.append((event_type, resource, snapshot))

    def load(self, table, ident):
        obj = self.s[table].get(ident)
        if obj is None:
            raise not_found(table[:-1])
        return obj

    def listing(self, query, table, filters, view):
        """`filters` is called after limit and starting_after are validated; it returns a predicate."""
        limit = q_int(query, "limit", 1, 100) or 10
        after = query.get("starting_after")
        objects = list(self.s[table].values())
        if after is not None:
            if after not in self.s[table]:
                raise invalid("starting_after", "starting_after is not a known id")
            objects = objects[list(self.s[table]).index(after) + 1:]
        matches = filters(query)
        found = [obj for obj in objects if matches(obj)]
        return {"object": "list", "data": [view(obj) for obj in found[:limit]], "has_more": len(found) > limit}

    # ----------------------------------------------------------- customers

    def email_in_use(self, email, except_id=None):
        return any(c["email"] == email and not c["deleted"] and c["id"] != except_id
                   for c in self.s["customers"].values())

    def customer_emit(self, event_type, customer):
        self.emit(event_type, customer["id"], lambda: dict(customer))

    def customer_create(self, body):
        email = f_email(body, required=True)
        name = f_str(body, "name", 1, 100, nullable=True)
        metadata = f_metadata(body)
        if self.email_in_use(email):
            raise conflict("email_taken", "another customer has this email")
        customer = {"id": self.new_id("cus"), "object": "customer", "email": email, "name": pick(name, None),
                    "metadata": pick(metadata, {}), "deleted": False, "created": self.now()}
        self.s["customers"][customer["id"]] = customer
        self.customer_emit("customer.created", customer)
        return 201, customer

    def customer_get(self, ident, query):
        return self.load("customers", ident)

    def customer_update(self, ident, body):
        customer = self.load("customers", ident)
        changes = {"email": f_email(body, required=False), "name": f_str(body, "name", 1, 100, nullable=True),
                   "metadata": f_metadata(body)}
        if customer["deleted"]:
            raise conflict("customer_deleted", "the customer is deleted")
        if changes["email"] is not MISSING and self.email_in_use(changes["email"], ident):
            raise conflict("email_taken", "another customer has this email")
        customer.update({k: v for k, v in changes.items() if v is not MISSING})
        self.customer_emit("customer.updated", customer)
        return customer

    def customer_delete(self, ident, body):
        customer = self.load("customers", ident)
        if customer["deleted"]:
            raise conflict("customer_deleted", "the customer is already deleted")
        if any(i["customer"] == ident and i["status"] in ("draft", "open") for i in self.s["invoices"].values()):
            raise conflict("customer_has_unsettled_invoices", "the customer has draft or open invoices")
        customer["deleted"] = True
        self.customer_emit("customer.deleted", customer)
        return customer

    def customer_list(self, query):
        def filters(q):
            email = q.get("email")
            include_deleted = q_bool(q, "include_deleted")
            return lambda c: ((email is None or c["email"] == email.lower())
                              and (include_deleted or not c["deleted"]))
        return self.listing(query, "customers", filters, dict)

    def customer_balance(self, ident, query):
        self.load("customers", ident)
        rows = {}
        for invoice in self.s["invoices"].values():
            if invoice["customer"] != ident or invoice["status"] not in ("open", "paid"):
                continue
            view = self.invoice_view(invoice)
            row = rows.setdefault(invoice["currency"], {"currency": invoice["currency"], "invoiced": 0, "paid": 0,
                                                        "refunded": 0, "outstanding": 0})
            row["invoiced"] += view["total"]
            row["paid"] += view["amount_paid"]
            row["refunded"] += view["amount_refunded"]
            row["outstanding"] += view["amount_due"]
        return {"object": "balance", "customer": ident, "currencies": [rows[c] for c in sorted(rows)]}

    # ------------------------------------------------- products and prices

    def simple_emit(self, event_type, obj):
        self.emit(event_type, obj["id"], lambda: dict(obj))

    def product_create(self, body):
        name = f_str(body, "name", 1, 100, required=True)
        description = f_str(body, "description", 0, 500, nullable=True)
        active = f_bool(body, "active")
        product = {"id": self.new_id("prod"), "object": "product", "name": name,
                   "description": pick(description, None), "active": pick(active, True), "created": self.now()}
        self.s["products"][product["id"]] = product
        self.simple_emit("product.created", product)
        return 201, product

    def product_get(self, ident, query):
        return self.load("products", ident)

    def product_update(self, ident, body):
        product = self.load("products", ident)
        changes = {"name": f_str(body, "name", 1, 100), "description": f_str(body, "description", 0, 500, nullable=True),
                   "active": f_bool(body, "active")}
        archived = product["active"] and changes["active"] is False
        product.update({k: v for k, v in changes.items() if v is not MISSING})
        self.simple_emit("product.updated", product)
        if archived:
            for price in self.s["prices"].values():
                if price["product"] == ident and price["active"]:
                    price["active"] = False
                    self.simple_emit("price.updated", price)
        return product

    def product_list(self, query):
        def filters(q):
            active = q_bool(q, "active")
            return lambda p: active is None or p["active"] == active
        return self.listing(query, "products", filters, dict)

    def price_create(self, body):
        product = f_ref(body, "product", self.s["products"])
        currency = f_currency(body, "currency")
        unit_amount = f_int(body, "unit_amount", 0, MAX_AMOUNT, required=True)
        active = f_bool(body, "active")
        if not self.s["products"][product]["active"]:
            raise conflict("product_inactive", "the product is not active")
        price = {"id": self.new_id("price"), "object": "price", "product": product, "currency": currency,
                 "unit_amount": unit_amount, "active": pick(active, True), "created": self.now()}
        self.s["prices"][price["id"]] = price
        self.simple_emit("price.created", price)
        return 201, price

    def price_get(self, ident, query):
        return self.load("prices", ident)

    def price_update(self, ident, body):
        price = self.load("prices", ident)
        for name in ("product", "currency", "unit_amount"):
            f_immutable(body, name)
        active = f_bool(body, "active")
        if active is True and not self.s["products"][price["product"]]["active"]:
            raise conflict("product_inactive", "the product is not active")
        if active is not MISSING:
            price["active"] = active
        self.simple_emit("price.updated", price)
        return price

    def price_list(self, query):
        def filters(q):
            product = q.get("product")
            active = q_bool(q, "active")
            currency = q.get("currency")
            return lambda p: ((product is None or p["product"] == product)
                              and (active is None or p["active"] == active)
                              and (currency is None or p["currency"] == currency))
        return self.listing(query, "prices", filters, dict)

    # ------------------------------------------------------------ invoices

    def invoice_view(self, invoice):
        lines = [dict(line, amount=line["quantity"] * line["unit_amount"]) for line in invoice["lines"]]
        subtotal = sum(line["amount"] for line in lines)
        discount = invoice["discount"]
        if discount is None:
            discount_amount = 0
        elif discount["kind"] == "percent":
            discount_amount = half_up(subtotal * discount["value"])
        else:
            discount_amount = min(discount["value"], subtotal)
        taxable = subtotal - discount_amount
        tax_amount = half_up(taxable * invoice["tax_rate_bps"])
        total = taxable + tax_amount
        payments = [p for p in self.s["payments"].values() if p["invoice"] == invoice["id"]]
        amount_paid = sum(p["amount"] for p in payments)
        view = dict(invoice, lines=lines)
        view.update({
            "subtotal": subtotal, "discount_amount": discount_amount, "tax_amount": tax_amount, "total": total,
            "amount_paid": amount_paid, "amount_refunded": sum(p["amount_refunded"] for p in payments),
            "amount_due": 0 if invoice["status"] == "void" else total - amount_paid,
        })
        return view

    def invoice_emit(self, event_type, invoice):
        self.emit(event_type, invoice["id"], lambda: self.invoice_view(invoice))

    def draft(self, invoice):
        if invoice["status"] != "draft":
            raise conflict("invoice_not_draft", "the invoice is not a draft")

    def invoice_create(self, body):
        customer = f_ref(body, "customer", self.s["customers"])
        currency = f_currency(body, "currency")
        tax_rate_bps = f_int(body, "tax_rate_bps", 0, 10000)
        discount = f_discount(body)
        memo = f_str(body, "memo", 0, 500, nullable=True)
        if self.s["customers"][customer]["deleted"]:
            raise conflict("customer_deleted", "the customer is deleted")
        invoice = {"id": self.new_id("inv"), "object": "invoice", "customer": customer, "status": "draft",
                   "number": None, "currency": currency, "memo": pick(memo, None),
                   "tax_rate_bps": pick(tax_rate_bps, 0), "discount": pick(discount, None), "lines": [],
                   "created": self.now()}
        self.s["invoices"][invoice["id"]] = invoice
        self.invoice_emit("invoice.created", invoice)
        return 201, self.invoice_view(invoice)

    def invoice_get(self, ident, query):
        return self.invoice_view(self.load("invoices", ident))

    def invoice_update(self, ident, body):
        invoice = self.load("invoices", ident)
        f_immutable(body, "customer")
        f_immutable(body, "currency")
        changes = {"tax_rate_bps": f_int(body, "tax_rate_bps", 0, 10000), "discount": f_discount(body),
                   "memo": f_str(body, "memo", 0, 500, nullable=True)}
        self.draft(invoice)
        invoice.update({k: v for k, v in changes.items() if v is not MISSING})
        self.invoice_emit("invoice.updated", invoice)
        return self.invoice_view(invoice)

    def invoice_delete(self, ident, body):
        invoice = self.load("invoices", ident)
        self.draft(invoice)
        del self.s["invoices"][ident]
        response = {"id": ident, "object": "invoice", "deleted": True}
        self.emit("invoice.deleted", ident, lambda: dict(response))
        return response

    def invoice_list(self, query):
        def filters(q):
            customer = q.get("customer")
            status = q.get("status")
            if status is not None and status not in INVOICE_STATUSES:
                raise invalid("status", "status must be draft, open, paid or void")
            currency = q.get("currency")
            return lambda i: ((customer is None or i["customer"] == customer)
                              and (status is None or i["status"] == status)
                              and (currency is None or i["currency"] == currency))
        return self.listing(query, "invoices", filters, self.invoice_view)

    def invoice_finalize(self, ident, body):
        invoice = self.load("invoices", ident)
        self.draft(invoice)
        if not invoice["lines"]:
            raise conflict("invoice_empty", "the invoice has no lines")
        self.s["invoice_counter"] += 1
        invoice["number"] = f"INV-{self.s['invoice_counter']:06d}"
        invoice["status"] = "open"
        self.invoice_emit("invoice.finalized", invoice)
        if self.invoice_view(invoice)["total"] == 0:
            invoice["status"] = "paid"
            self.invoice_emit("invoice.paid", invoice)
        return self.invoice_view(invoice)

    def invoice_void(self, ident, body):
        invoice = self.load("invoices", ident)
        if invoice["status"] != "open":
            raise conflict("invoice_not_open", "the invoice is not open")
        if any(p["invoice"] == ident for p in self.s["payments"].values()):
            raise conflict("invoice_has_payments", "the invoice has payments")
        invoice["status"] = "void"
        self.invoice_emit("invoice.voided", invoice)
        return self.invoice_view(invoice)

    # ---------------------------------------------------------- line items

    def load_line(self, invoice_id, line_id):
        invoice = self.load("invoices", invoice_id)
        for line in invoice["lines"]:
            if line["id"] == line_id:
                return invoice, line
        raise not_found("line item")

    def line_create(self, ident, body):
        invoice = self.load("invoices", ident)
        from_price = "price" in body
        if from_price == ("unit_amount" in body):
            raise invalid("price", "send exactly one of price and unit_amount")
        price = None
        if from_price:
            price = self.s["prices"][f_ref(body, "price", self.s["prices"])]
            description = f_str(body, "description", 1, 200)
            unit_amount = price["unit_amount"]
        else:
            description = f_str(body, "description", 1, 200, required=True)
            unit_amount = f_int(body, "unit_amount", 0, MAX_AMOUNT, required=True)
        quantity = f_int(body, "quantity", 1, 10000)
        self.draft(invoice)
        if price is not None:
            if not price["active"]:
                raise conflict("price_inactive", "the price is not active")
            if price["currency"] != invoice["currency"]:
                raise conflict("currency_mismatch", "the price has a different currency")
            if description is MISSING:
                description = self.s["products"][price["product"]]["name"]
        invoice["lines"].append({"id": self.new_id("li"), "object": "line_item",
                                 "price": price["id"] if price else None, "description": description,
                                 "quantity": pick(quantity, 1), "unit_amount": unit_amount})
        self.invoice_emit("invoice.updated", invoice)
        return 201, self.invoice_view(invoice)

    def line_update(self, ident, line_id, body):
        invoice, line = self.load_line(ident, line_id)
        changes = {"description": f_str(body, "description", 1, 200), "quantity": f_int(body, "quantity", 1, 10000)}
        self.draft(invoice)
        line.update({k: v for k, v in changes.items() if v is not MISSING})
        self.invoice_emit("invoice.updated", invoice)
        return self.invoice_view(invoice)

    def line_delete(self, ident, line_id, body):
        invoice, line = self.load_line(ident, line_id)
        self.draft(invoice)
        invoice["lines"].remove(line)
        self.invoice_emit("invoice.updated", invoice)
        return self.invoice_view(invoice)

    # ------------------------------------------------ payments and refunds

    @staticmethod
    def payment_view(payment):
        return dict(payment, refunded=payment["amount_refunded"] == payment["amount"])

    def payment_create(self, body):
        invoice = self.s["invoices"][f_ref(body, "invoice", self.s["invoices"])]
        amount = f_int(body, "amount", 1, MAX_AMOUNT, required=True)
        method = f_enum(body, "method", PAYMENT_METHODS)
        if invoice["status"] != "open":
            raise conflict("invoice_not_open", "the invoice is not open")
        due = self.invoice_view(invoice)["amount_due"]
        if amount > due:
            raise conflict("amount_too_large", f"only {due} is due")
        payment = {"id": self.new_id("pay"), "object": "payment", "invoice": invoice["id"],
                   "customer": invoice["customer"], "currency": invoice["currency"], "amount": amount,
                   "amount_refunded": 0, "method": pick(method, "card"), "created": self.now()}
        self.s["payments"][payment["id"]] = payment
        self.emit("payment.created", payment["id"], lambda: self.payment_view(payment))
        if amount == due:
            invoice["status"] = "paid"
            self.invoice_emit("invoice.paid", invoice)
        return 201, self.payment_view(payment)

    def payment_get(self, ident, query):
        return self.payment_view(self.load("payments", ident))

    def payment_list(self, query):
        def filters(q):
            invoice, customer = q.get("invoice"), q.get("customer")
            return lambda p: ((invoice is None or p["invoice"] == invoice)
                              and (customer is None or p["customer"] == customer))
        return self.listing(query, "payments", filters, self.payment_view)

    def refund_create(self, body):
        payment = self.s["payments"][f_ref(body, "payment", self.s["payments"])]
        amount = f_int(body, "amount", 1, MAX_AMOUNT)
        reason = f_enum(body, "reason", REFUND_REASONS, nullable=True)
        remaining = payment["amount"] - payment["amount_refunded"]
        if remaining == 0:
            raise conflict("payment_fully_refunded", "the payment is fully refunded")
        amount = pick(amount, remaining)
        if amount > remaining:
            raise conflict("amount_too_large", f"only {remaining} can be refunded")
        refund = {"id": self.new_id("re"), "object": "refund", "payment": payment["id"],
                  "invoice": payment["invoice"], "customer": payment["customer"], "currency": payment["currency"],
                  "amount": amount, "reason": pick(reason, None), "created": self.now()}
        self.s["refunds"][refund["id"]] = refund
        payment["amount_refunded"] += amount
        self.simple_emit("refund.created", refund)
        if amount == remaining:
            self.emit("payment.refunded", payment["id"], lambda: self.payment_view(payment))
        return 201, refund

    def refund_get(self, ident, query):
        return self.load("refunds", ident)

    def refund_list(self, query):
        def filters(q):
            payment, invoice = q.get("payment"), q.get("invoice")
            return lambda r: ((payment is None or r["payment"] == payment)
                              and (invoice is None or r["invoice"] == invoice))
        return self.listing(query, "refunds", filters, dict)

    # --------------------------------------------------- events and report

    def event_get(self, ident, query):
        return self.load("events", ident)

    def event_list(self, query):
        def filters(q):
            event_type, resource = q.get("type"), q.get("resource")
            return lambda e: ((event_type is None or e["type"] == event_type)
                              and (resource is None or e["resource"] == resource))
        return self.listing(query, "events", filters, dict)

    def revenue_report(self, query):
        start = q_int(query, "from")
        end = q_int(query, "to")
        if start is not None and end is not None and start > end:
            raise invalid("to", "to must not be smaller than from")
        customer = query.get("customer")

        def counted(obj):
            return ((customer is None or obj["customer"] == customer)
                    and (start is None or obj["created"] >= start)
                    and (end is None or obj["created"] <= end))

        rows = {}

        def row(currency):
            return rows.setdefault(currency, {"currency": currency, "paid": 0, "refunded": 0, "net": 0,
                                              "payment_count": 0})

        for payment in filter(counted, self.s["payments"].values()):
            row(payment["currency"])["paid"] += payment["amount"]
            row(payment["currency"])["payment_count"] += 1
        for refund in filter(counted, self.s["refunds"].values()):
            row(refund["currency"])["refunded"] += refund["amount"]
        for entry in rows.values():
            entry["net"] = entry["paid"] - entry["refunded"]
        return {"object": "revenue_report", "currencies": [rows[c] for c in sorted(rows)]}


# ---------------------------------------------------------------------- http


def make_handler(app):
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def respond(self):
            length = int(self.headers.get("Content-Length") or 0)
            raw = self.rfile.read(length) if length > 0 else b""
            headers = {name.lower(): value for name, value in self.headers.items()}
            with lock:
                status, body, extra = app.handle(self.command, self.path, headers, raw)
            payload = json.dumps(body).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            for name, value in extra.items():
                self.send_header(name, value)
            self.end_headers()
            self.wfile.write(payload)

        do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = respond

        def log_message(self, *args):
            pass

    return Handler


def load_keys(environ):
    keys = {key.strip() for key in environ.get("TALLYD_API_KEYS", "").split(",")} - {""}
    return keys or {DEFAULT_KEY}


def main():
    parser = argparse.ArgumentParser(description="tallyd")
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--data", required=True)
    args = parser.parse_args()
    app = App(Store(args.data), load_keys(os.environ))
    ThreadingHTTPServer(("127.0.0.1", args.port), make_handler(app)).serve_forever()


if __name__ == "__main__":
    main()
