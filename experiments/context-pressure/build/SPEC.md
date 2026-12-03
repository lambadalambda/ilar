# tallyd: an invoicing and ledger API

## 1. Your task

Build `tallyd`, an HTTP JSON API for customers, products, prices, invoices, payments and refunds. This
document is the complete specification.

Rules for the work:

- Create `server.py` in the current working directory. You may add more Python modules beside it.
- Use the Python 3 standard library only (Python 3.11 or newer). No third-party packages.
- The server is started as:

  ```
  python3 server.py --port PORT --data DATA_DIR
  ```

- A hidden test suite checks the behaviour of your server against this specification, over HTTP. Each test
  gives full or no credit, so every section counts. The work is finished when the whole specification is
  implemented.
- The specification is long. Implement it section by section and test your server with real HTTP requests as
  you go.

Words such as "must" describe required behaviour. Where this document says that something is "not specified",
you can choose any behaviour.

## 2. Process and transport

- The server listens on `127.0.0.1` on the TCP port given by `--port`.
- `--data` names a directory. If it does not exist, create it. The server keeps all its state in this
  directory. The file format is your choice.
- The server must answer `GET /health` not later than 5 seconds after start.
- The server runs until it is killed. It can be killed at any time between two requests, also with SIGKILL.
  All state changes of a request must be on disk before the response is sent (see section 16).
- Requests arrive one at a time. Each request can come on a new connection. The server must answer each
  request in less than 2 seconds.
- Each response has a body that is one JSON object encoded as UTF-8, and the header `Content-Type:
  application/json`.
- Request bodies are JSON objects encoded as UTF-8. The server does not examine the `Content-Type` of
  requests.
- Header names are case-insensitive.
- The path of a request is the part before `?`. Query parameter values are percent-decoded. Unknown query
  parameters are ignored. If a query parameter occurs more than once, the behaviour is not specified.

### 2.1 Health

`GET /health` returns `200` with exactly `{"status": "ok"}`. This endpoint needs no authentication. It is the
only one.

## 3. Authentication

All paths other than `/health` need an API key in the request header:

```
Authorization: Bearer <key>
```

- The valid keys come from the environment variable `TALLYD_API_KEYS`, read at start. It contains one or more
  keys separated by commas. Whitespace around each key is removed and empty entries are ignored.
- If `TALLYD_API_KEYS` is not set, or contains no key, there is exactly one valid key: `sk_test_tallyd`.
- If `TALLYD_API_KEYS` contains at least one key, `sk_test_tallyd` is valid only if it is in the list.
- All keys see the same data. There are no tenants.
- If the header is missing, does not have the form `Bearer <key>`, or the key is not valid, the response is
  `401` with error code `unauthorized`.

## 4. Conventions

### 4.1 Types

- **string**: a JSON string. Lengths are in Unicode code points. Strings are stored as given, without
  trimming.
- **integer**: a JSON number without fraction and without exponent. `true`, `false`, `"5"` and `5.5` are not
  integers.
- **boolean**: JSON `true` or `false` only.
- **amount**: an integer in minor units (cents) from 0 to 99999999, unless a field gives a different range.
- **currency**: a string of exactly three lower-case ASCII letters (`a` to `z`), for example `usd`. `USD` is
  not valid.
- **timestamp**: an integer, Unix time in seconds. Timestamps never decrease from one created object to the
  next.

`null` is a valid value only for fields that say "or null". For all other fields, `null` is an invalid value.

### 4.2 Objects and ids

Each object has a string `id` and a string `object` that names its type. An id is a fixed prefix followed by
one or more characters from `A-Z a-z 0-9`. Ids are unique and are never used again. Apart from the prefix, the
format is your choice.

| Type      | `object` value | id prefix |
|-----------|----------------|-----------|
| Customer  | `customer`     | `cus_`    |
| Product   | `product`      | `prod_`   |
| Price     | `price`        | `price_`  |
| Invoice   | `invoice`      | `inv_`    |
| Line item | `line_item`    | `li_`     |
| Payment   | `payment`      | `pay_`    |
| Refund    | `refund`       | `re_`     |
| Event     | `event`        | `evt_`    |

Each object except the line item has a `created` timestamp that is set when the object is created and never
changes.

Successful responses contain exactly the fields that this document lists for the object or the response
body: no field is missing and there are no additional fields. The JSON examples show all fields of each
object. Fields that refer to another object (for example `customer` on an invoice) contain the id of that
object, not the object.

### 4.3 Status codes

| Status | Use |
|--------|-----|
| `200`  | Successful `GET`, `PATCH`, `DELETE`, and `POST` actions (`finalize`, `void`) |
| `201`  | A `POST` that created an object (this includes adding a line item) |
| `400`  | Body that is not a JSON object, or invalid input |
| `401`  | Authentication failure |
| `404`  | Unknown route, or unknown object id in the path |
| `405`  | Known path with a method that the path does not have |
| `409`  | The request is valid but is in conflict with the current state |

### 4.4 Errors

Each response with status `400` or higher has this body:

```json
{"error": {"code": "validation_error", "message": "email is required", "param": "email"}}
```

- `code`: one of the code strings in the table below. Clients rely on it.
- `message`: a non-empty string for humans. The text is your choice.
- `param`: for `validation_error`, the name of the invalid body field, query parameter or header. For all
  other codes, `null`.

| Status | `code` | Meaning |
|--------|--------|---------|
| 400 | `invalid_json` | The body is not valid JSON, or is not a JSON object |
| 400 | `validation_error` | A field, query parameter or header is invalid |
| 401 | `unauthorized` | Missing or invalid API key |
| 404 | `not_found` | Unknown route or unknown id in the path |
| 405 | `method_not_allowed` | The path exists, the method does not |
| 409 | `idempotency_conflict` | Idempotency key used again with a different request |
| 409 | `email_taken` | Another customer that is not deleted has this email |
| 409 | `customer_deleted` | The customer is deleted |
| 409 | `customer_has_unsettled_invoices` | The customer has `draft` or `open` invoices |
| 409 | `product_inactive` | The product of the price is not active |
| 409 | `price_inactive` | The price is not active |
| 409 | `currency_mismatch` | The price currency is not the invoice currency |
| 409 | `invoice_not_draft` | The operation needs an invoice with status `draft` |
| 409 | `invoice_not_open` | The operation needs an invoice with status `open` |
| 409 | `invoice_empty` | The invoice has no line items |
| 409 | `invoice_has_payments` | The invoice has one or more payments |
| 409 | `amount_too_large` | The amount is larger than the amount that remains |
| 409 | `payment_fully_refunded` | Nothing remains to refund on the payment |

### 4.5 Order of checks

When a request has more than one problem, the response reports the first problem in this order:

1. **Authentication** (`401`). This comes first for all paths other than `/health`, also for paths that do not
   exist.
2. **Route** (`404 not_found` if no route has this path; `405 method_not_allowed` if the path matches a route
   of this document but not with this method). In route patterns, `{id}` and `{line_id}` match one non-empty
   path segment. The route check does not look at whether the object exists: `PUT /v1/customers/abc` is a
   `405`.
3. **Body parse**, for `POST` and `PATCH` only (`400 invalid_json`). A request without body (no
   `Content-Length`, or a length of 0) is the same as the body `{}`. Bodies of `GET` and `DELETE` requests are
   ignored.
4. **Idempotency**, for `POST` only (section 12).
5. **Objects in the path** (`404 not_found`), left to right.
6. **Validation** (`400 validation_error`). Fields are examined in the order of the field table of the
   endpoint, top to bottom. The first invalid field goes into `param`. A required field that is missing is
   invalid. For list endpoints the order is: `limit`, `starting_after`, then the filters in table order.
7. **State checks** (`409`), in the order given for the endpoint.

A request that fails changes no state and writes no events. (The only exception is the stored idempotency
record, section 12.)

Unknown fields in a request body are ignored.

For every `PATCH` endpoint, all fields are optional. A field that is not in the body does not change.

A field that must contain the id of an existing object (for example `customer` in an invoice body) is invalid
if it is not a string or if no such object exists. This is a `validation_error` (`400`) with the field name in
`param`, not a `404`.

## 5. Lists and pagination

All list endpoints behave the same way.

Response (`200`):

```json
{"object": "list", "data": [], "has_more": false}
```

- **Order**: creation order, oldest first. This order is stable: it is the same in every response and after a
  restart.
- `limit` (query): how many objects to return at most. A string of decimal digits with a value from 1 to 100.
  Default: 10. Other values are a `validation_error` with `param` `limit`.
- `starting_after` (query): the id of an existing object of the listed type. The list then contains only
  objects that were created after that object. If no object of the listed type has this id, the response is a
  `validation_error` with `param` `starting_after`. The object that `starting_after` names does not need to
  match the filters. A deleted customer still exists (section 6). A deleted invoice does not.
- **Filters**: each endpoint has its own filter parameters. An object must match all supplied filters. Filters
  apply before `limit`.
  - A boolean filter accepts exactly `true` or `false`. Other values are a `validation_error` with the
    parameter name in `param`.
  - A filter that takes an id (for example `customer`) is not examined: an unknown id gives an empty list.
- `has_more`: `true` if at least one more object that matches the filters comes after the last object of
  `data`. Otherwise `false`.
- `data` is always an array. It is empty when nothing matches.

To get the next page, a client sends the `id` of the last object of `data` as `starting_after`.

## 6. Customers

```json
{"id": "cus_000001", "object": "customer", "email": "ada@example.com", "name": "Ada Lovelace",
 "metadata": {"tier": "gold"}, "deleted": false, "created": 1700000000}
```

Field rules (this table is also the validation order):

| Field | Type | Rules |
|-------|------|-------|
| `email` | string | Required on create. 3 to 254 characters, exactly one `@`, at least one character before and one after the `@`, no whitespace character. Stored and returned in lower case. |
| `name` | string or null | 1 to 100 characters. Default `null`. |
| `metadata` | object | At most 10 keys. Each key has 1 to 40 characters. Each value is a string of 0 to 200 characters. Default `{}`. All violations have `param` `metadata`. |

Email addresses are unique among customers that are not deleted. The comparison uses the lower-case form.

Customers are soft-deleted: a deleted customer keeps its id and all its fields, has `deleted: true`, and can
still be read by id. Its email becomes free for other customers.

### `POST /v1/customers`

Creates a customer. Response `201` with the customer.

State checks: `email_taken`.

### `GET /v1/customers/{id}`

Returns the customer, also when it is deleted. `404` for an unknown id.

### `PATCH /v1/customers/{id}`

Changes `email`, `name` and/or `metadata`. All fields are optional. A field that is not in the body does not
change. `metadata` replaces the whole map, there is no merge. `name: null` clears the name.

State checks, in order:

1. `customer_deleted` if the customer is deleted.
2. `email_taken` if a different customer that is not deleted has the new email. To set the email that the
   customer already has is not a conflict.

Response `200` with the customer.

### `DELETE /v1/customers/{id}`

Soft-deletes the customer. Response `200` with the customer, which now has `deleted: true`.

State checks, in order:

1. `customer_deleted` if the customer is already deleted.
2. `customer_has_unsettled_invoices` if the customer has at least one invoice with status `draft` or `open`.

### `GET /v1/customers`

Lists customers. Deleted customers are not in the list unless `include_deleted=true`.

| Filter | Meaning |
|--------|---------|
| `email` | Customers whose email is equal to the lower-case form of the value |
| `include_deleted` | Boolean. `true` also lists deleted customers. Default `false`. |

### `GET /v1/customers/{id}/balance`

Returns what the customer was invoiced and what the customer paid, for each currency. It also works for
deleted customers.

```json
{
  "object": "balance",
  "customer": "cus_000001",
  "currencies": [
    {"currency": "eur", "invoiced": 5000, "paid": 2000, "refunded": 500, "outstanding": 3000}
  ]
}
```

Only invoices of this customer with status `open` or `paid` count. Invoices with status `draft` or `void` are
ignored. For each currency:

- `invoiced`: sum of `total`
- `paid`: sum of `amount_paid`
- `refunded`: sum of `amount_refunded`
- `outstanding`: sum of `amount_due`

`currencies` has one entry for each currency with at least one invoice that counts, sorted by currency code in
ascending order. It is `[]` when no invoice counts.

## 7. Products

```json
{"id": "prod_000001", "object": "product", "name": "Consulting hour", "description": null, "active": true,
 "created": 1700000000}
```

| Field | Type | Rules |
|-------|------|-------|
| `name` | string | Required on create. 1 to 100 characters. |
| `description` | string or null | 0 to 500 characters. Default `null`. |
| `active` | boolean | Default `true`. |

Products cannot be deleted. A product that is not active is "archived".

### `POST /v1/products`

Creates a product. Response `201`.

### `GET /v1/products/{id}`

Returns the product.

### `PATCH /v1/products/{id}`

Changes `name`, `description` and/or `active`. Response `200` with the product.

Archive rule: when this request changes `active` from `true` to `false`, all prices of the product that are
active become inactive in the same request. When `active` changes back to `true`, the prices stay inactive.

### `GET /v1/products`

| Filter | Meaning |
|--------|---------|
| `active` | Boolean. Products whose `active` has this value. |

## 8. Prices

```json
{"id": "price_000001", "object": "price", "product": "prod_000001", "currency": "usd", "unit_amount": 1500,
 "active": true, "created": 1700000000}
```

| Field | Type | Rules |
|-------|------|-------|
| `product` | string | Required on create. The id of an existing product. |
| `currency` | currency | Required on create. |
| `unit_amount` | amount | Required on create. 0 to 99999999. |
| `active` | boolean | Default `true`. |

`product`, `currency` and `unit_amount` never change after creation.

### `POST /v1/prices`

Creates a price. Response `201`.

State checks: `product_inactive` if the product is not active (whatever the value of `active` in the body).

### `GET /v1/prices/{id}`

Returns the price.

### `PATCH /v1/prices/{id}`

Only `active` can change. If the body contains `product`, `currency` or `unit_amount` (with any value, also
the current one), the response is a `validation_error` with that field in `param`. The table order applies.

State checks: `product_inactive` if the body sets `active` to `true` and the product is not active.

Response `200` with the price.

### `GET /v1/prices`

| Filter | Meaning |
|--------|---------|
| `product` | Prices of the product with this id |
| `active` | Boolean. Prices whose `active` has this value. |
| `currency` | Prices whose currency is equal to the value (no validation) |

## 9. Invoices

```json
{
  "id": "inv_000001",
  "object": "invoice",
  "customer": "cus_000001",
  "status": "open",
  "number": "INV-000001",
  "currency": "usd",
  "memo": null,
  "tax_rate_bps": 1900,
  "discount": {"kind": "percent", "value": 1000},
  "lines": [
    {"id": "li_000001", "object": "line_item", "price": "price_000001", "description": "Consulting hour",
     "quantity": 3, "unit_amount": 1500, "amount": 4500}
  ],
  "subtotal": 4500, "discount_amount": 450, "tax_amount": 770, "total": 4820,
  "amount_paid": 1000, "amount_refunded": 0, "amount_due": 3820,
  "created": 1700000000
}
```

### 9.1 Fields

Fields that a client can set (this table is also the validation order):

| Field | Type | Rules |
|-------|------|-------|
| `customer` | string | Required on create. The id of an existing customer (a deleted customer exists). Cannot change. |
| `currency` | currency | Required on create. Cannot change. |
| `tax_rate_bps` | integer | 0 to 10000. Tax rate in basis points: 1900 is 19 %. Default 0. |
| `discount` | object or null | See below. Default `null`. |
| `memo` | string or null | 0 to 500 characters. Default `null`. |

`discount` is `null` or an object with two fields:

- `kind`: `"percent"` or `"fixed"`
- `value`: an integer. For `percent`: basis points from 1 to 10000 (1000 is 10 %). For `fixed`: an amount from
  1 to 99999999 in the invoice currency.

A `discount` that is not `null` and does not obey these rules is a `validation_error` with `param` `discount`.
Other keys in the object are ignored and not stored. The response contains only `kind` and `value`.

Fields that the server computes:

| Field | Meaning |
|-------|---------|
| `status` | `draft`, `open`, `paid` or `void` (section 9.3) |
| `number` | `null` while `draft`. A string after finalization (section 9.3). |
| `lines` | The line items, in the order in which they were added |
| `subtotal`, `discount_amount`, `tax_amount`, `total` | Section 9.2 |
| `amount_paid` | Sum of the `amount` of all payments of the invoice |
| `amount_refunded` | Sum of the `amount` of all refunds of those payments |
| `amount_due` | `total - amount_paid`. Always 0 when the status is `void`. |

Refunds do not change `amount_paid`, `amount_due` or `status`.

A line item has these fields:

| Field | Meaning |
|-------|---------|
| `id`, `object` | `li_...`, `"line_item"` |
| `price` | The id of the price the line was made from, or `null` |
| `description` | string |
| `quantity` | integer, 1 to 10000 |
| `unit_amount` | amount for one unit |
| `amount` | `quantity * unit_amount` |

### 9.2 Totals

All values are integers in minor units. The rounding function is

```
round_half_up(n, d) = floor((2 * n + d) / (2 * d))        (n >= 0, d > 0)
```

It rounds `n / d` to the nearest integer, and exactly one half rounds up: 2.5 becomes 3, 0.5 becomes 1, 2.4
becomes 2. Use integer arithmetic. Do not use floating point and do not use a "round half to even" function
(the Python built-in `round` is one).

```
line.amount     = line.quantity * line.unit_amount
subtotal        = sum of line.amount
discount_amount = 0                                        if discount is null
                = round_half_up(subtotal * value, 10000)   if kind is "percent"
                = min(value, subtotal)                     if kind is "fixed"
taxable         = subtotal - discount_amount
tax_amount      = round_half_up(taxable * tax_rate_bps, 10000)
total           = taxable + tax_amount
```

The totals are always up to date: each change of the lines, the discount or the tax rate shows immediately in
the invoice.

Examples:

| Lines (quantity x unit_amount) | discount | tax_rate_bps | subtotal | discount_amount | tax_amount | total |
|---|---|---|---|---|---|---|
| 3 x 1500 | percent 1000 | 1900 | 4500 | 450 | 770 | 4820 |
| 1 x 250 | null | 100 | 250 | 0 | 3 | 253 |
| 1 x 125 | percent 1000 | 0 | 125 | 13 | 0 | 112 |
| 1 x 300 | fixed 500 | 1900 | 300 | 300 | 0 | 0 |

### 9.3 Status

```
draft --finalize--> open --payments reach total--> paid
                    open --void--> void
draft --delete--> (gone)
```

- A new invoice is `draft`. Only a `draft` invoice can be changed: its fields, its lines, or deletion.
- **Finalize** moves `draft` to `open` and sets `number`.
- An `open` invoice becomes `paid` in the request in which `amount_paid` becomes equal to `total`.
- An invoice whose `total` is 0 at finalization becomes `paid` immediately, in the finalize request. It is
  never `open`.
- **Void** moves `open` to `void`. It is possible only while the invoice has no payments.
- `paid` and `void` are final.

Numbering: the server keeps one global counter that starts at 0. Each finalization adds 1 to the counter and
sets `number` to `INV-` followed by the counter as a decimal number, padded with zeros on the left to at least
6 digits. The first finalized invoice of a data directory is `INV-000001`, the second `INV-000002`. The
counter survives restarts. Numbers are never used again. Draft invoices, deleted invoices and failed requests
do not use a number. A void invoice keeps its number.

### 9.4 Invoice endpoints

#### `POST /v1/invoices`

Creates a `draft` invoice without lines. Response `201`.

State checks: `customer_deleted` if the customer is deleted.

#### `GET /v1/invoices/{id}`

Returns the invoice.

#### `PATCH /v1/invoices/{id}`

Changes `tax_rate_bps`, `discount` and/or `memo`. If the body contains `customer` or `currency` (with any
value), the response is a `validation_error` with that field in `param`. The table order applies.

State checks: `invoice_not_draft` if the status is not `draft`.

Response `200` with the invoice.

#### `DELETE /v1/invoices/{id}`

Deletes a `draft` invoice permanently. After that, the id is unknown (`404`) and the invoice is in no list.

State checks: `invoice_not_draft` if the status is not `draft`.

Response `200`:

```json
{"id": "inv_000001", "object": "invoice", "deleted": true}
```

#### `GET /v1/invoices`

| Filter | Meaning |
|--------|---------|
| `customer` | Invoices of the customer with this id |
| `status` | One of `draft`, `open`, `paid`, `void`. Other values are a `validation_error` with `param` `status`. |
| `currency` | Invoices whose currency is equal to the value (no validation) |

#### `POST /v1/invoices/{id}/finalize`

The body is ignored (but it must be empty or a JSON object).

State checks, in order:

1. `invoice_not_draft` if the status is not `draft`.
2. `invoice_empty` if the invoice has no lines.

Sets `number`, and the status to `open` (or `paid` if `total` is 0). Response `200` with the invoice.

#### `POST /v1/invoices/{id}/void`

The body is ignored (but it must be empty or a JSON object).

State checks, in order:

1. `invoice_not_open` if the status is not `open`.
2. `invoice_has_payments` if at least one payment exists for the invoice (also if it was refunded).

Sets the status to `void`. Response `200` with the invoice.

### 9.5 Line item endpoints

All three endpoints return the **whole invoice** (not the line item).

#### `POST /v1/invoices/{id}/lines`

Adds a line at the end of `lines`. Response `201` with the invoice.

There are two kinds of line. A line "from a price" has `price` in the body. A "custom" line has `unit_amount`
in the body. "In the body" means that the key exists, with any value.

| Field | Type | Rules |
|-------|------|-------|
| `price` | string | Exactly one of `price` and `unit_amount` must be in the body. If both or none are there, `param` is `price`. If `price` is there, it must be the id of an existing price. |
| `description` | string | 1 to 200 characters. Required for a custom line. Optional for a line from a price: the default is the current `name` of the product of the price. |
| `unit_amount` | amount | Custom lines only. 0 to 99999999. |
| `quantity` | integer | 1 to 10000. Default 1. |

For a line from a price, the line gets `price` = the price id and `unit_amount` = the `unit_amount` of the
price. For a custom line, `price` is `null`. The line keeps its `description` and `unit_amount` when the
product or the price changes later.

State checks, in order:

1. `invoice_not_draft` if the invoice status is not `draft`.
2. `price_inactive` if the price is not active.
3. `currency_mismatch` if the price currency is not the invoice currency.

#### `PATCH /v1/invoices/{id}/lines/{line_id}`

| Field | Type | Rules |
|-------|------|-------|
| `description` | string | 1 to 200 characters. |
| `quantity` | integer | 1 to 10000. |

`404` if the invoice does not exist or has no line with this id. State checks: `invoice_not_draft`. Response
`200` with the invoice. The line keeps its position in `lines`.

#### `DELETE /v1/invoices/{id}/lines/{line_id}`

Removes the line. `404` if the invoice does not exist or has no line with this id. State checks:
`invoice_not_draft`. Response `200` with the invoice.

## 10. Payments

A payment records money received for an `open` invoice. An invoice can have many partial payments.

```json
{"id": "pay_000001", "object": "payment", "invoice": "inv_000001", "customer": "cus_000001", "currency": "usd",
 "amount": 1000, "amount_refunded": 0, "refunded": false, "method": "card", "created": 1700000000}
```

- `customer` and `currency` are copied from the invoice.
- `amount_refunded` is the sum of the `amount` of the refunds of this payment.
- `refunded` is `true` only when `amount_refunded` is equal to `amount`.

### `POST /v1/payments`

| Field | Type | Rules |
|-------|------|-------|
| `invoice` | string | Required. The id of an existing invoice. |
| `amount` | integer | Required. 1 to 99999999. |
| `method` | string | One of `card`, `bank_transfer`, `cash`. Default `card`. |

State checks, in order:

1. `invoice_not_open` if the invoice status is not `open`.
2. `amount_too_large` if `amount` is larger than the `amount_due` of the invoice. Over-payment is not
   possible.

Creates the payment. The `amount_paid` of the invoice grows by `amount`. If the `amount_due` of the invoice is
now 0, the invoice becomes `paid`. Response `201` with the payment.

### `GET /v1/payments/{id}`

Returns the payment.

### `GET /v1/payments`

| Filter | Meaning |
|--------|---------|
| `invoice` | Payments of the invoice with this id |
| `customer` | Payments of the customer with this id |

## 11. Refunds

A refund gives back a part or all of one payment. A payment can have many partial refunds.

```json
{"id": "re_000001", "object": "refund", "payment": "pay_000001", "invoice": "inv_000001",
 "customer": "cus_000001", "currency": "usd", "amount": 400, "reason": null, "created": 1700000000}
```

`invoice`, `customer` and `currency` are copied from the payment.

### `POST /v1/refunds`

| Field | Type | Rules |
|-------|------|-------|
| `payment` | string | Required. The id of an existing payment. |
| `amount` | integer | 1 to 99999999. Default: all that remains, `payment.amount - payment.amount_refunded`. |
| `reason` | string or null | One of `duplicate`, `fraudulent`, `requested_by_customer`, or `null`. Default `null`. |

State checks, in order:

1. `payment_fully_refunded` if nothing remains (`amount_refunded` is equal to `amount`).
2. `amount_too_large` if `amount` is larger than what remains.

Creates the refund. The `amount_refunded` of the payment and of its invoice grow by `amount`. Nothing else
changes on the invoice. Refunds are possible for payments of `open` and of `paid` invoices. Response `201`
with the refund.

### `GET /v1/refunds/{id}`

Returns the refund.

### `GET /v1/refunds`

| Filter | Meaning |
|--------|---------|
| `payment` | Refunds of the payment with this id |
| `invoice` | Refunds whose `invoice` is this id |

## 12. Idempotency

A client can send the header `Idempotency-Key` with any `POST` request, to repeat the request safely. The
header is ignored for all other methods.

The server keeps one record for each key it has seen. The record contains the path of the request, the parsed
body, and the status and body of the response. Records are global: they do not depend on the API key. They
never expire and they survive restarts.

Idempotency is step 4 of the order of checks (section 4.5): after authentication, route and body parse. Thus
`401`, route errors and `invalid_json` responses never make a record.

When a `POST` request has the header:

1. If the key is empty or longer than 255 characters, the response is a `validation_error` with `param`
   `Idempotency-Key`. No record is made.
2. If a record exists for the key:
   - If the path is the same and the body is equal, the server **replays** the stored response: same status,
     same body, and the additional response header `Idempotent-Replayed: true`. The request is not processed
     again: no state changes, no events.
   - If not, the response is `409 idempotency_conflict`. The record stays as it is. The conflict response is
     not recorded.
3. If no record exists, the request is processed as usual and the response is recorded, **whatever its
   status**: `2xx` responses, and also `400 validation_error`, `404` (unknown object in the path) and `409`
   responses. A later request with the same key, path and body gets the recorded error again, also when the
   request would be successful now.

Details:

- Bodies are compared as JSON values. The order of object keys and whitespace make no difference. No body is
  equal to `{}`. Unknown fields are a part of the body.
- Paths are compared without the query string.
- A response that is not a replay must not have the header `Idempotent-Replayed`.
- `POST` requests without the header are never deduplicated: two equal requests create two objects.

## 13. Events

The server keeps an append-only log. Each state change adds one event. Events are never changed and never
deleted.

```json
{"id": "evt_000001", "object": "event", "type": "customer.created", "resource": "cus_000001",
 "data": {"id": "cus_000001", "object": "customer", "...": "..."}, "created": 1700000000}
```

- `type`: one of the type names of the table below.
- `resource`: the id of the object that the event is about.
- `data`: the full API representation of that object, as it was at the end of the request that wrote the
  event. `data` never changes later. For `invoice.deleted`, `data` is the response body of the delete request.

Each successful request writes the events of this table, in the order given. Requests that are not in the
table (all `GET` requests), failed requests and idempotent replays write no events.

| Request | Events (in order), with the object in `resource` |
|---------|--------------------------------------------------|
| `POST /v1/customers` | `customer.created` (customer) |
| `PATCH /v1/customers/{id}` | `customer.updated` (customer) |
| `DELETE /v1/customers/{id}` | `customer.deleted` (customer) |
| `POST /v1/products` | `product.created` (product) |
| `PATCH /v1/products/{id}` | `product.updated` (product); then one `price.updated` (price) for each price that the archive rule made inactive, in creation order of the prices |
| `POST /v1/prices` | `price.created` (price) |
| `PATCH /v1/prices/{id}` | `price.updated` (price) |
| `POST /v1/invoices` | `invoice.created` (invoice) |
| `PATCH /v1/invoices/{id}` | `invoice.updated` (invoice) |
| `DELETE /v1/invoices/{id}` | `invoice.deleted` (invoice) |
| `POST /v1/invoices/{id}/lines` | `invoice.updated` (invoice) |
| `PATCH /v1/invoices/{id}/lines/{line_id}` | `invoice.updated` (invoice) |
| `DELETE /v1/invoices/{id}/lines/{line_id}` | `invoice.updated` (invoice) |
| `POST /v1/invoices/{id}/finalize` | `invoice.finalized` (invoice); then `invoice.paid` (invoice) if the total is 0 |
| `POST /v1/invoices/{id}/void` | `invoice.voided` (invoice) |
| `POST /v1/payments` | `payment.created` (payment); then `invoice.paid` (invoice) if the invoice became `paid` |
| `POST /v1/refunds` | `refund.created` (refund); then `payment.refunded` (payment) if the payment is now fully refunded |

A successful `PATCH` always writes its `updated` event, also when no value changed (for example with the body
`{}`).

There are no other event types. A partial payment writes no invoice event. A partial refund writes no payment
event.

### `GET /v1/events`

Lists events, oldest first (section 5). Events of one request are in the order of the table.

| Filter | Meaning |
|--------|---------|
| `type` | Events whose `type` is equal to the value (no validation) |
| `resource` | Events whose `resource` is equal to the value |

### `GET /v1/events/{id}`

Returns the event. `404` for an unknown id.

## 14. Revenue report

### `GET /v1/reports/revenue`

Sums payments and refunds for each currency, over a range of `created` timestamps.

| Query parameter | Type | Rules |
|-----------------|------|-------|
| `from` | decimal digits | Optional. Lower limit, inclusive. Default: no lower limit. |
| `to` | decimal digits | Optional. Upper limit, inclusive. Default: no upper limit. |
| `customer` | string | Optional. Count only payments and refunds of this customer. Not examined: an unknown id gives an empty report. |

Validation, in order: `from` must be a string of decimal digits (`param` `from`); `to` must be a string of
decimal digits (`param` `to`); if both are there, `from` must not be larger than `to` (`param` `to`).

Response `200`:

```json
{
  "object": "revenue_report",
  "currencies": [
    {"currency": "eur", "paid": 7000, "refunded": 500, "net": 6500, "payment_count": 3},
    {"currency": "usd", "paid": 1200, "refunded": 0, "net": 1200, "payment_count": 1}
  ]
}
```

For each currency:

- `paid`: sum of the `amount` of the payments whose `created` is in the range
- `payment_count`: the number of those payments
- `refunded`: sum of the `amount` of the refunds whose `created` is in the range (the `created` of the refund
  counts, not that of its payment)
- `net`: `paid - refunded`

`currencies` has one entry for each currency that has at least one payment or one refund in the range, sorted
by currency code in ascending order. The status of the invoice makes no difference.

## 15. Route summary

| Method | Path | Section |
|--------|------|---------|
| GET | `/health` | 2.1 |
| POST, GET | `/v1/customers` | 6 |
| GET, PATCH, DELETE | `/v1/customers/{id}` | 6 |
| GET | `/v1/customers/{id}/balance` | 6 |
| POST, GET | `/v1/products` | 7 |
| GET, PATCH | `/v1/products/{id}` | 7 |
| POST, GET | `/v1/prices` | 8 |
| GET, PATCH | `/v1/prices/{id}` | 8 |
| POST, GET | `/v1/invoices` | 9.4 |
| GET, PATCH, DELETE | `/v1/invoices/{id}` | 9.4 |
| POST | `/v1/invoices/{id}/finalize` | 9.4 |
| POST | `/v1/invoices/{id}/void` | 9.4 |
| POST | `/v1/invoices/{id}/lines` | 9.5 |
| PATCH, DELETE | `/v1/invoices/{id}/lines/{line_id}` | 9.5 |
| POST, GET | `/v1/payments` | 10 |
| GET | `/v1/payments/{id}` | 10 |
| POST, GET | `/v1/refunds` | 11 |
| GET | `/v1/refunds/{id}` | 11 |
| GET | `/v1/events` | 13 |
| GET | `/v1/events/{id}` | 13 |
| GET | `/v1/reports/revenue` | 14 |

These are all the routes. For `405`, the server must recognise at least the methods `GET`, `POST`, `PUT`,
`PATCH` and `DELETE` on these paths. Paths with a trailing slash are not specified.

## 16. Persistence

All state survives a restart on the same data directory:

- all objects with all their fields, also deleted customers
- the creation order of the objects, and thus the order and the pagination of all lists
- the event log, with its order
- the invoice number counter
- the idempotency records
- the id counters or whatever makes sure that new ids are different from all earlier ids, also from the ids of
  deleted invoices

The server can be killed with SIGKILL directly after it sent a response. A server that is started again on the
same directory must then show the result of that request. Write the state before you send the response, and
write it in a way that a kill cannot leave a damaged file (for example: write a temporary file, then rename
it).

After a restart, the rules still apply to the old data: emails are still unique, numbers continue, replays
still work.
