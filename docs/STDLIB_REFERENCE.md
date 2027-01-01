# NTNT Standard Library Reference

> **Auto-generated from source code doc comments** - Do not edit directly.
>
> Last updated: v0.6.14

## Table of Contents

- [Global Builtins](#global-builtins)
- [std/auth](#stdauth)
- [std/collections](#stdcollections)
- [std/concurrent](#stdconcurrent)
- [std/crypto](#stdcrypto)
- [std/csv](#stdcsv)
- [std/db/postgres](#stddbpostgres)
- [std/db/sqlite](#stddbsqlite)
- [std/email](#stdemail)
- [std/env](#stdenv)
- [std/fs](#stdfs)
- [std/http](#stdhttp)
- [std/http/server](#stdhttpserver)
- [std/jobs](#stdjobs)
- [std/json](#stdjson)
- [std/kv](#stdkv)
- [std/log](#stdlog)
- [std/markdown](#stdmarkdown)
- [std/math](#stdmath)
- [std/net](#stdnet)
- [std/netmon](#stdnetmon)
- [std/path](#stdpath)
- [std/process](#stdprocess)
- [std/secrets](#stdsecrets)
- [std/string](#stdstring)
- [std/time](#stdtime)
- [std/url](#stdurl)
- [std/validate](#stdvalidate)

---

## Global Builtins

These functions are available everywhere without importing.

| Function | Description |
|----------|-------------|
| [`Err(error: Any)`](#err) | Wraps a value in Result::Err. |
| [`Ok(value: Any)`](#ok) | Wraps a value in Result::Ok. |
| [`Some(value: Any)`](#some) | Wraps a value in Option::Some. |
| [`abs(x: Int \| Float)`](#abs) | Returns the absolute value of a number. |
| [`all(arr: Array, predicate: Function)`](#all) | True if the predicate is truthy for every element. |
| [`any(arr: Array, predicate: Function)`](#any) | True if the predicate is truthy for at least one element. |
| [`assert(condition: Bool)`](#assert) | Asserts a condition is truthy, throws ContractViolation if not. |
| [`ceil(x: Int \| Float)`](#ceil) | Rounds up to the nearest integer. |
| [`clamp(x: Int \| Float, min_val: Int \| Float, max_val: Int \| Float)`](#clamp) | Constrains a value between a minimum and maximum. |
| [`compile(path: String)`](#compile) | Pre-compile a template file for repeated rendering. |
| [`count(arr: Array \| String, predicate_or_substr: Function \| String)`](#count) | Count array elements matching a predicate, or substring occurrences in a string. |
| [`delete(pattern: String, handler: Function, options?: Map<String, Any>)`](#delete) | Registers a DELETE route handler. |
| [`enable_cors(options?: Map)`](#enable_cors) | Enable CORS (Cross-Origin Resource Sharing) for the HTTP server. |
| [`enable_csp(options?: Map \| Bool)`](#enable_csp) | Enable Content-Security-Policy headers for the HTTP server. |
| [`filter(arr: Array, predicate: Function)`](#filter) | Return the elements for which the predicate is truthy. |
| [`find(arr: Array, predicate: Function)`](#find) | Return the first element for which the predicate is truthy, or None. |
| [`flat_map(arr: Array, fn: Function)`](#flat_map) | Apply a function to each element and flatten the results into a single array. |
| [`float(x: Int \| Float \| String)`](#float) | Converts a value to float without throwing on parse failure. |
| [`floor(x: Int \| Float)`](#floor) | Rounds down to the nearest integer. |
| [`get(pattern: String, handler: Function, options?: Map<String, Any>)`](#get) | Registers a GET route handler. |
| [`int(x: Int \| Float \| String \| Bool)`](#int) | Converts a value to integer without throwing on parse failure. |
| [`int_or(value: Any, fallback: Int)`](#int_or) | Converts a value to an integer, returning a local fallback on failure. |
| [`is_array(val: Any)`](#is_array) | Returns true if the value is an Array. |
| [`is_bool(val: Any)`](#is_bool) | Returns true if the value is a Bool. |
| [`is_err(res: Result<Any, Any>)`](#is_err) | Checks if a Result is Err. |
| [`is_float(val: Any)`](#is_float) | Returns true if the value is a Float. |
| [`is_int(val: Any)`](#is_int) | Returns true if the value is an integer. |
| [`is_map(val: Any)`](#is_map) | Returns true if the value is a Map (dictionary/object). |
| [`is_none(val: Any)`](#is_none) | Checks if a value is Option::None. |
| [`is_ok(res: Result<Any, Any>)`](#is_ok) | Checks if a Result is Ok. |
| [`is_some(val: Any)`](#is_some) | Checks if a value is Option::Some. |
| [`is_string(val: Any)`](#is_string) | Returns true if the value is a String. |
| [`jobs(directory: String)`](#jobs) | Auto-discover and register job definitions from .tnt files in a directory. |
| [`len(x: String \| Array \| Map)`](#len) | Returns the length of a string, array, or map. |
| [`libs(directory: String)`](#libs) | Auto-import all .tnt files from a directory. |
| [`listen(port: Int, options?: Map<String, Any>)`](#listen) | Since v0.5.4 options accept literal host, readiness (none/json), fixture (Bool), suppress_server_header and suppress_cache_control (Bool, require fixture=true). Fixture defaults to loopback and rejects exposed hosts. Security policy is unchanged. JSON readiness is one flushed NTNT_READY line after bind with actual host/port. Port 0 selects an OS-assigned port. Startup errors propagate; no false readiness. Since v0.6.0 `realtime` accepts positive Int max_connections (1024), max_topics (256), max_event_bytes (65536), max_payload_bytes (33554432). Event bytes must not exceed payload bytes. Limits are process-wide, fixed before readiness, and shared by HTTP workers and in-process tasks. Primary setup uses defaults; too many live setup buses fail startup. Secondary setup uses the configured caps: allow space for transient setup buses alongside live ones. With a live setup bus or explicit realtime map, all workers initialize before binding/readiness; errors fail startup and the shared initialization deadline is 10 seconds. An empty realtime map opts in when buses are created only in handlers. This does not verify source/endpoint-generation compatibility. Changing limits requires a process restart, not hot reload. Starts an HTTP server on the given port. |
| [`max(a: Int \| Float, b: Int \| Float)`](#max) | Returns the larger of two numbers. |
| [`min(a: Int \| Float, b: Int \| Float)`](#min) | Returns the smaller of two numbers. |
| [`new_server()`](#new_server) | Resets the server, clearing all registered routes. |
| [`on_shutdown(handler: Function)`](#on_shutdown) | Register a function to run when the server shuts down. |
| [`patch(pattern: String, handler: Function, options?: Map<String, Any>)`](#patch) | Registers a PATCH route handler. |
| [`post(pattern: String, handler: Function, options?: Map<String, Any>)`](#post) | Registers a POST route handler. |
| [`pow(base: Int \| Float, exp: Int \| Float)`](#pow) | Raises base to the power of exponent. |
| [`print(value: Any)`](#print) | Prints values to stdout, one per line. |
| [`push(arr: Array, item: Any)`](#push) | Appends an item to an array, returns a new array. |
| [`put(pattern: String, handler: Function, options?: Map<String, Any>)`](#put) | Registers a PUT route handler. |
| [`reduce(arr: Array, initial: Any, fn: Function)`](#reduce) | Reduce an array to a single value by applying a function cumulatively. |
| [`render(compiled: Map, data: Map)`](#render) | Render a pre-compiled template with data. |
| [`response_headers(headers: Map<String, String>)`](#response_headers) | Set default response headers for this listener before listen() or a server block. Explicit response headers win. Repeated calls replace names ignoring case; changes require a restart. Set-Cookie and transport headers are reserved. |
| [`round(x: Int \| Float, decimals?: Int)`](#round) | Rounds to the nearest integer, or to N decimal places. |
| [`serve_static(prefix: String, directory: String, options?: Map)`](#serve_static) | Serve static files from a directory under a URL prefix. |
| [`sign(x: Int \| Float)`](#sign) | Returns the sign of a number: -1, 0, or 1. |
| [`sort_desc(arr: Array, key_or_fn?: String \| Function)`](#sort_desc) | Sort an array in descending order. |
| [`sqrt(x: Int \| Float)`](#sqrt) | Returns the square root of a number. |
| [`str(x: Any)`](#str) | Converts any value to its string representation. |
| [`template(path: String, data: Map)`](#template) | Load and render an external HTML template with data. |
| [`transform(arr: Array, fn: Function)`](#transform) | Apply a function to each element of an array, returning a new array. |
| [`trunc(x: Int \| Float)`](#trunc) | Truncates a number toward zero. |
| [`type(x: Any)`](#type) | Returns the type name of a value as a string. |
| [`typeof(x: Any)`](#typeof) | Returns the type name of a value as a string. |
| [`unwrap(x: Option<Any> \| Result<Any, Any>)`](#unwrap) | Extracts the value from Some or Ok, panics on None or Err. |
| [`unwrap_or(x: Option<Any> \| Result<Any, Any>, default: Any)`](#unwrap_or) | Extracts the value from Some or Ok, returns default on None or Err. |
| [`use_middleware(handler: Function)`](#use_middleware) | Register a middleware function for the HTTP server. |

#### `Err`

```ntnt
Err(error: Any) -> Result<Any, Any>
```

Wraps a value in Result::Err.

Creates a Result representing a failed outcome. Use to return error values from operations that can fail.

**Parameters:**

- `error` — The error value to wrap

**Returns:** A Result containing the error value

**Examples:**

```ntnt
Err("not found")  // => Err("not found")  // Wrap error message
Err(404)  // => Err(404)  // Wrap error code
```

**See also:** `Ok`, `is_ok`, `is_err`, `unwrap`, `unwrap_or`, `Some`

*Since v0.1.0*

---

#### `Ok`

```ntnt
Ok(value: Any) -> Result<Any, Any>
```

Wraps a value in Result::Ok.

Creates a Result representing a successful outcome. Use to return success values from operations that can fail.

**Parameters:**

- `value` — The success value to wrap

**Returns:** A Result containing the success value

**Examples:**

```ntnt
Ok(42)  // => Ok(42)  // Wrap success value
Ok("data")  // => Ok("data")  // Wrap success string
```

**See also:** `Err`, `is_ok`, `is_err`, `unwrap`, `unwrap_or`, `Some`

*Since v0.1.0*

---

#### `Some`

```ntnt
Some(value: Any) -> Option<Any>
```

Wraps a value in Option::Some.

Creates an Option that contains a value. Use to represent the presence of a value in optional contexts.

**Parameters:**

- `value` — The value to wrap

**Returns:** An Option containing the value

**Examples:**

```ntnt
Some(42)  // => Some(42)  // Wrap integer in Option
Some("hello")  // => Some("hello")  // Wrap string in Option
```

**See also:** `is_some`, `is_none`, `unwrap`, `unwrap_or`, `Ok`, `Err`

*Since v0.1.0*

---

#### `abs`

```ntnt
abs(x: Int | Float) -> Int | Float
```

Returns the absolute value of a number.

Preserves the input type: Int in, Int out; Float in, Float out.

**Parameters:**

- `x` — The number to take the absolute value of

**Examples:**

```ntnt
abs(-5)  // => 5  // Absolute value of negative integer
abs(-3.14)  // => 3.14  // Absolute value of negative float
```

**Errors:**

- **TypeError**: abs() requires a number — *Fix: Pass an Int or Float*

**See also:** `sign`, `min`, `max`, `clamp`

*Since v0.1.0*

---

#### `all`

```ntnt
all(arr: Array, predicate: Function) -> Bool
```

True if the predicate is truthy for every element.

**Examples:**

```ntnt
all([1, 2, 3], fn(x) { x > 0 })  // => true  // Every element positive
```

**See also:** `filter`, `find`, `any`, `all`, `count`, `transform`

*Since v0.2.0*

---

#### `any`

```ntnt
any(arr: Array, predicate: Function) -> Bool
```

True if the predicate is truthy for at least one element.

**Examples:**

```ntnt
any([1, 2, 3], fn(x) { x > 2 })  // => true  // Some element over 2
```

**See also:** `filter`, `find`, `any`, `all`, `count`, `transform`

*Since v0.2.0*

---

#### `assert`

```ntnt
assert(condition: Bool) -> Unit
```

Asserts a condition is truthy, throws ContractViolation if not.

Used for runtime invariant checks. Any falsy value (false, 0, "", None, Unit) triggers the assertion failure.

**Parameters:**

- `condition` — The condition to check

**Examples:**

```ntnt
assert(1 + 1 == 2)  // => Unit  // Passing assertion
```

**Errors:**

- **ContractViolation**: Assertion failed — *Fix: Ensure the condition evaluates to a truthy value*

*Since v0.1.0*

---

#### `ceil`

```ntnt
ceil(x: Int | Float) -> Int
```

Rounds up to the nearest integer.

Always rounds toward positive infinity. Int values pass through unchanged.

**Parameters:**

- `x` — The number to round up

**Returns:** The ceiling value as Int

**Examples:**

```ntnt
ceil(3.1)  // => 4  // Ceil of positive float
ceil(-2.9)  // => -2  // Ceil rounds toward positive infinity
```

**Errors:**

- **TypeError**: ceil() requires a number — *Fix: Pass an Int or Float*

**See also:** `floor`, `round`, `trunc`

*Since v0.1.0*

---

#### `clamp`

```ntnt
clamp(x: Int | Float, min_val: Int | Float, max_val: Int | Float) -> Int | Float
```

Constrains a value between a minimum and maximum.

Returns min_val if x < min_val, max_val if x > max_val, otherwise returns x. When all three arguments are Int, returns Int. If any is Float, returns Float.

**Parameters:**

- `x` — The value to clamp
- `min_val` — The minimum bound
- `max_val` — The maximum bound

**Returns:** The clamped value

**Examples:**

```ntnt
clamp(15, 0, 10)  // => 10  // Clamped to maximum
clamp(-5, 0, 10)  // => 0  // Clamped to minimum
clamp(5, 0, 10)  // => 5  // Value within range
clamp(5, 0.0, 10.0)  // => 5.0  // Mixed numbers return a Float
```

**Errors:**

- **TypeError**: clamp() requires numbers — *Fix: Pass three numbers*

**See also:** `min`, `max`, `abs`

*Since v0.1.0*

---

#### `compile`

```ntnt
compile(path: String) -> Map
```

Pre-compile a template file for repeated rendering.

Loads and caches a template file, returning a compiled template handle (a Map with a `_template_id` field). Use with `render()` for better performance when rendering the same template multiple times (e.g. in a loop or across requests). The template is automatically reloaded if the file changes (mtime-based cache invalidation).

**Parameters:**

- `path` — Path to the template file (e.g. "views/layout.html")

**Returns:** A compiled template handle (Map with `_template_id` and `path`)

**Examples:**

```ntnt
compile("views/layout.html")  // => { "_template_id": 1, "path": "views/layout.html" }  // Pre-compile a template
```

**See also:** `render`, `template`

*Since v0.3.0*

---

#### `count`

```ntnt
count(arr: Array | String, predicate_or_substr: Function | String) -> Int
```

Count array elements matching a predicate, or substring occurrences in a string.

**Examples:**

```ntnt
count([1, 2, 3], fn(x) { x > 1 })  // => 2  // Count matching elements
```

**See also:** `filter`, `find`, `any`, `all`, `count`, `transform`

*Since v0.2.0*

---

#### `delete`

```ntnt
delete(pattern: String, handler: Function, options?: Map<String, Any>) -> Unit
```

Registers a DELETE route handler.

The pattern can include path parameters using {param} syntax. The handler function receives a Request and must return a Response.

**Parameters:**

- `pattern` — The URL pattern to match (e.g. "/users/{id}")
- `handler` — A function(req: Request) -> Response
- `options` — Optional `rate`, `max_body` (bytes or a KB, MB or GB size overriding `NTNT_MAX_BODY_SIZE`), `body` (`"file"` streams to a private file and leaves `req.body` empty) and `before_body` (a function that can refuse the request before its body is read). See `put` for file lifetime.

**Examples:**

```ntnt
delete("/users/{id}", fn(req) { return json(map { "deleted": true }) })  // => Unit  // Register user deletion route
```

**Errors:**

- **TypeError**: Invalid route options — *Fix: Use the string file for body and a byte count or size such as 64MB for max_body*

**See also:** `get`, `post`, `put`, `patch`, `listen`

*Since v0.1.0*

---

#### `enable_cors`

```ntnt
enable_cors(options?: Map) -> Unit
```

Enable CORS (Cross-Origin Resource Sharing) for the HTTP server.

Configures the server to automatically handle CORS preflight (OPTIONS) requests and add appropriate CORS headers to all responses. Must be called before `listen()`.

Options map: - `origins`: String or Array<String> of allowed origins (default: ["*"]) - `methods`: Array<String> of allowed HTTP methods (default: standard methods) - `headers`: Array<String> of allowed request headers - `credentials`: Bool to allow credentials (default: false) - `max_age`: Int preflight cache duration in seconds (default: 86400)

**Parameters:**

- `options` — Optional configuration map

**Returns:** Unit

**Examples:**

```ntnt
enable_cors()  // Enable CORS with defaults (allow all origins)
enable_cors(map { "origins": ["https://example.com"], "credentials": true })  // Restrict to specific origin
```

**See also:** `listen`, `get`, `post`

*Since v0.3.11*

---

#### `enable_csp`

```ntnt
enable_csp(options?: Map | Bool) -> Unit
```

Enable Content-Security-Policy headers for the HTTP server.

Configures the server to include CSP headers on all responses. Call with no arguments for sensible defaults, a map of directives to customize, or `false` to disable CSP entirely. Must be called before `listen()`.

Default directives: `default-src 'self'`, `script-src 'self'`, `style-src 'self' 'unsafe-inline'`, `img-src 'self' data: https:`, `font-src 'self'`, `connect-src 'self'`, `frame-ancestors 'none'`, `base-uri 'self'`, `form-action 'self'`.

Options map keys are CSP directive names with string values. Use `report_only: true` to use the Report-Only header instead.

**Parameters:**

- `options` — Optional CSP configuration map or `false` to disable

**Returns:** Unit

**Examples:**

```ntnt
enable_csp()  // Enable CSP with sensible defaults
enable_csp(map { "script-src": "'self' 'unsafe-inline'", "style-src": "'self' 'unsafe-inline' https://fonts.googleapis.com" })  // Custom CSP directives
enable_csp(false)  // Disable CSP entirely
```

**See also:** `enable_cors`, `listen`

*Since v0.4.4*

---

#### `filter`

```ntnt
filter(arr: Array, predicate: Function) -> Array
```

Return the elements for which the predicate is truthy.

**Examples:**

```ntnt
filter([1, 2, 3], fn(x) { x > 1 })  // => [2, 3]  // Keep elements over 1
```

**See also:** `filter`, `find`, `any`, `all`, `count`, `transform`

*Since v0.2.0*

---

#### `find`

```ntnt
find(arr: Array, predicate: Function) -> Option<Any>
```

Return the first element for which the predicate is truthy, or None.

**Examples:**

```ntnt
find([1, 2, 3], fn(x) { x > 1 })  // => Some(2)  // First element over 1
```

**See also:** `filter`, `find`, `any`, `all`, `count`, `transform`

*Since v0.2.0*

---

#### `flat_map`

```ntnt
flat_map(arr: Array, fn: Function) -> Array
```

Apply a function to each element and flatten the results into a single array.

Like `transform()` but when the function returns an array, its elements are flattened into the result rather than nested. Non-array return values are included as-is.

**Parameters:**

- `arr` — The array to flat-map
- `fn` — A function(element) -> value_or_array

**Returns:** A flattened array of results

**Examples:**

```ntnt
flat_map([[1, 2], [3, 4]], fn(x) { x })  // => [1, 2, 3, 4]  // Flatten nested arrays
flat_map([1, 2, 3], fn(x) { [x, x * 10] })  // => [1, 10, 2, 20, 3, 30]  // Expand each element
```

**See also:** `transform`, `filter`, `reduce`

*Since v0.3.0*

---

#### `float`

```ntnt
float(x: Int | Float | String) -> Result<Float, String>
```

Converts a value to float without throwing on parse failure.

Accepts Int (widens), Float (identity), and String (parses decimal). Returns Ok(Float) on success and Err(String) when the value cannot be converted.

**Parameters:**

- `x` — The value to convert

**Returns:** Result containing the float value, or Err with a parse/conversion message

**Examples:**

```ntnt
float(42)  // => Ok(42.0)  // Integer widened to float
float("3.14")  // => Ok(3.14)  // String parsed to float
float("none")  // => Err("Cannot parse as float: none")  // Invalid strings are handleable
```

**See also:** `int`, `str`, `unwrap`

*Since v0.1.0*

---

#### `floor`

```ntnt
floor(x: Int | Float) -> Int
```

Rounds down to the nearest integer.

Always rounds toward negative infinity. Int values pass through unchanged.

**Parameters:**

- `x` — The number to round down

**Returns:** The floor value as Int

**Examples:**

```ntnt
floor(3.7)  // => 3  // Floor of positive float
floor(-2.1)  // => -3  // Floor rounds toward negative infinity
```

**Errors:**

- **TypeError**: floor() requires a number — *Fix: Pass an Int or Float*

**See also:** `ceil`, `round`, `trunc`

*Since v0.1.0*

---

#### `get`

```ntnt
get(pattern: String, handler: Function, options?: Map<String, Any>) -> Unit
```

Registers a GET route handler.

The pattern can include path parameters using {param} syntax. The handler function receives a Request and must return a Response.

**Parameters:**

- `pattern` — The URL pattern to match (e.g. "/users/{id}")
- `handler` — A function(req: Request) -> Response
- `options` — Optional `rate`, `max_body` (bytes or a KB, MB or GB size overriding `NTNT_MAX_BODY_SIZE`), `body` (`"file"` streams to a private file and leaves `req.body` empty) and `before_body` (a function that can refuse the request before its body is read). See `put` for file lifetime.

**Examples:**

```ntnt
get("/health", fn(req) { return json(map { "ok": true }) })  // => Unit  // Register health check route
```

**Errors:**

- **TypeError**: Invalid route options — *Fix: Use the string file for body and a byte count or size such as 64MB for max_body*

**See also:** `post`, `put`, `delete`, `patch`, `listen`

*Since v0.1.0*

---

#### `int`

```ntnt
int(x: Int | Float | String | Bool) -> Result<Int, String>
```

Converts a value to integer without throwing on parse failure.

Accepts Int (identity), Float (truncates toward zero), String (parses decimal), and Bool (true=1, false=0). Returns Ok(Int) on success and Err(String) when the value cannot be converted. Use `int(value) ?? default` for a fallback or `unwrap(int(value))` to preserve the old throwing behavior explicitly.

**Parameters:**

- `x` — The value to convert

**Returns:** Result containing the integer value, or Err with a parse/conversion message

**Examples:**

```ntnt
int(3.7)  // => Ok(3)  // Float truncated to int
int("42")  // => Ok(42)  // String parsed to int
int("none")  // => Err("Cannot parse as int: none")  // Invalid strings are handleable
```

**See also:** `int_or`, `float`, `str`, `unwrap`

*Since v0.1.0*

---

#### `int_or`

```ntnt
int_or(value: Any, fallback: Int) -> Int
```

Converts a value to an integer, returning a local fallback on failure.

Accepts the same convertible inputs as int(): Int, Float, String, and Bool. Invalid strings, None, and other unsupported values return fallback.

**Parameters:**

- `value` — The value to convert
- `fallback` — The integer returned when conversion fails

**Returns:** The converted integer or fallback

**Examples:**

```ntnt
int_or("42", 0)  // => 42  // String parsed to int
int_or("none", -1)  // => -1  // Invalid strings use the fallback
```

**Errors:**

- **TypeError**: int_or() fallback must be Int — *Fix: Pass an Int as the fallback argument*

**See also:** `int`, `float`, `unwrap`

*Since v0.5.5*

---

#### `is_array`

```ntnt
is_array(val: Any) -> Bool
```

Returns true if the value is an Array.

Use to distinguish arrays from other value types. Pairs with is_map(), is_string(), is_int(), is_float(), is_bool().

**Parameters:**

- `val` — Any value to test.

**Returns:** Bool — true if val is an Array, false otherwise.

**Examples:**

```ntnt
is_array([1, 2, 3])  // => true  // Array is an array
is_array(map { "a": 1 })  // => false  // Map is not an array
is_array("hello")  // => false  // String is not an array
```

**See also:** `is_map`, `is_string`, `is_int`, `typeof`

*Since v0.3.16*

---

#### `is_bool`

```ntnt
is_bool(val: Any) -> Bool
```

Returns true if the value is a Bool.

**Parameters:**

- `val` — Any value to test.

**Returns:** Bool — true if val is a Bool, false otherwise.

**Examples:**

```ntnt
is_bool(true)  // => true  // Bool is a bool
is_bool(1)  // => false  // Int is not a bool
```

**See also:** `is_int`, `is_string`, `typeof`

*Since v0.3.16*

---

#### `is_err`

```ntnt
is_err(res: Result<Any, Any>) -> Bool
```

Checks if a Result is Err.

Returns true if the Result contains an error, false if it is Ok.

**Parameters:**

- `res` — The Result to check

**Returns:** true if Err, false if Ok

**Examples:**

```ntnt
is_err(Err("fail"))  // => true  // Err is err
is_err(Ok(42))  // => false  // Ok is not err
```

**Errors:**

- **TypeError**: is_err() requires a Result — *Fix: Pass a Result value*

**See also:** `is_ok`, `Ok`, `Err`, `unwrap`, `unwrap_or`

*Since v0.1.0*

---

#### `is_float`

```ntnt
is_float(val: Any) -> Bool
```

Returns true if the value is a Float.

**Parameters:**

- `val` — Any value to test.

**Returns:** Bool — true if val is a Float, false otherwise.

**Examples:**

```ntnt
is_float(3.14)  // => true  // Float is a float
is_float(42)  // => false  // Int is not a float
```

**See also:** `is_int`, `is_string`, `typeof`

*Since v0.3.16*

---

#### `is_int`

```ntnt
is_int(val: Any) -> Bool
```

Returns true if the value is an integer.

**Parameters:**

- `val` — Any value to test.

**Returns:** Bool — true if val is an Int, false otherwise.

**Examples:**

```ntnt
is_int(42)  // => true  // Int is an int
is_int(3.14)  // => false  // Float is not an int
```

**See also:** `is_map`, `is_array`, `is_string`, `is_float`, `typeof`

*Since v0.3.16*

---

#### `is_map`

```ntnt
is_map(val: Any) -> Bool
```

Returns true if the value is a Map (dictionary/object).

Use to distinguish maps from other value types, especially when a function accepts either a Map or a primitive. Pairs with is_array(), is_string(), is_int(), is_float(), is_bool().

**Parameters:**

- `val` — Any value to test.

**Returns:** Bool — true if val is a Map, false otherwise.

**Examples:**

```ntnt
is_map(map { "a": 1 })  // => true  // Map is a map
is_map([1, 2, 3])  // => false  // Array is not a map
is_map("hello")  // => false  // String is not a map
is_map(None)  // => false  // None is not a map
```

**See also:** `is_array`, `is_string`, `is_int`, `typeof`

*Since v0.3.16*

---

#### `is_none`

```ntnt
is_none(val: Any) -> Bool
```

Checks if a value is Option::None.

Returns true only for Option::None. Returns false for Option::Some and for all non-Option values.

**Parameters:**

- `val` — The value to check

**Returns:** true if Option::None, false otherwise

**Examples:**

```ntnt
is_none(None)  // => true  // None is none
is_none(Some(42))  // => false  // Some is not none
is_none("hello")  // => false  // Non-Option values are not None
is_none(map { "a": 1 })  // => false  // Maps are not None
```

**See also:** `is_some`, `Some`, `unwrap`, `unwrap_or`

*Since v0.1.0*

---

#### `is_ok`

```ntnt
is_ok(res: Result<Any, Any>) -> Bool
```

Checks if a Result is Ok.

Returns true if the Result contains a success value, false if it is Err.

**Parameters:**

- `res` — The Result to check

**Returns:** true if Ok, false if Err

**Examples:**

```ntnt
is_ok(Ok(42))  // => true  // Ok is ok
is_ok(Err("fail"))  // => false  // Err is not ok
```

**Errors:**

- **TypeError**: is_ok() requires a Result — *Fix: Pass a Result value*

**See also:** `is_err`, `Ok`, `Err`, `unwrap`, `unwrap_or`

*Since v0.1.0*

---

#### `is_some`

```ntnt
is_some(val: Any) -> Bool
```

Checks if a value is Option::Some.

Returns true only for Option::Some. Returns false for Option::None and for all non-Option values. This is a strict Option check; for `Result` values, use `is_ok` or `is_err` instead.

**Parameters:**

- `val` — The value to check

**Returns:** true if the value is Option::Some, false otherwise

**Examples:**

```ntnt
is_some(Some(42))  // => true  // Some is some
is_some(None)  // => false  // None is not some
is_some("hello")  // => false  // Non-Option values are not Some
is_some(map { "a": 1 })  // => false  // Maps are not Some
```

**See also:** `is_none`, `Some`, `unwrap`, `unwrap_or`

*Since v0.1.0*

---

#### `is_string`

```ntnt
is_string(val: Any) -> Bool
```

Returns true if the value is a String.

**Parameters:**

- `val` — Any value to test.

**Returns:** Bool — true if val is a String, false otherwise.

**Examples:**

```ntnt
is_string("hello")  // => true  // String is a string
is_string(42)  // => false  // Int is not a string
```

**See also:** `is_map`, `is_array`, `is_int`, `typeof`

*Since v0.3.16*

---

#### `jobs`

```ntnt
jobs(directory: String) -> Int
```

Auto-discover and register job definitions from .tnt files in a directory.

Recursively scans the given directory for `.tnt` files and evaluates each one in the current interpreter context. Any `job` declarations in those files are registered in the global job runtime. This is the directory-based counterpart to `routes()` — it provides progressive disclosure for organizing job definitions across multiple files.

Files are evaluated in alphabetical order for deterministic registration. Each file has access to the interpreter's current imports and can use `import` to pull in shared modules from `lib/`.

In dev mode (hot-reload), the jobs directory is tracked for changes. New or modified `.tnt` files are automatically re-evaluated on the next hot-reload cycle.

**Parameters:**

- `directory` — Path to the jobs directory, relative to the current .tnt file (e.g., "jobs/")

**Returns:** Number of .tnt files discovered and evaluated

**Examples:**

```ntnt
jobs("jobs/")  // => 3  // Auto-discover all job files in the jobs/ directory
```

**See also:** `routes`, `listen`

*Since v0.4.6*

---

#### `len`

```ntnt
len(x: String | Array | Map) -> Int
```

Returns the length of a string, array, or map.

For strings, returns the number of bytes. For arrays, returns the number of elements. For maps, returns the number of key-value pairs.

**Parameters:**

- `x` — The value to measure

**Returns:** The length as an integer

**Examples:**

```ntnt
len("hello")  // => 5  // String length
len([1, 2, 3])  // => 3  // Array length
len(map { "a": 1, "b": 2 })  // => 2  // Map length
```

**Errors:**

- **TypeError**: len() requires a string, array, or map — *Fix: Pass a String, Array, or Map*

**See also:** `type`, `is_empty`

*Since v0.1.0*

---

#### `libs`

```ntnt
libs(directory: String) -> Unit
```

Auto-import all .tnt files from a directory.

Recursively scans the given directory for `.tnt` files and evaluates each one in a fresh module environment. All exports are injected flat into the current scope (no namespace), so you can call functions directly.

Files are evaluated in alphabetical order for deterministic resolution. In dev mode, collisions emit a warning and the last-loaded definition wins.

**Parameters:**

- `directory` — Path to the libs directory, relative to the current .tnt file (e.g., "lib/")

**Returns:** Unit

**Examples:**

```ntnt
libs("lib/")  // Auto-load all lib files into the current scope
```

**See also:** `routes`, `jobs`, `import`

*Since v0.4.7*

---

#### `listen`

```ntnt
listen(port: Int, options?: Map<String, Any>) -> Unit
```

Since v0.5.4 options accept literal host, readiness (none/json), fixture (Bool), suppress_server_header and suppress_cache_control (Bool, require fixture=true). Fixture defaults to loopback and rejects exposed hosts. Security policy is unchanged. JSON readiness is one flushed NTNT_READY line after bind with actual host/port. Port 0 selects an OS-assigned port. Startup errors propagate; no false readiness. Since v0.6.0 `realtime` accepts positive Int max_connections (1024), max_topics (256), max_event_bytes (65536), max_payload_bytes (33554432). Event bytes must not exceed payload bytes. Limits are process-wide, fixed before readiness, and shared by HTTP workers and in-process tasks. Primary setup uses defaults; too many live setup buses fail startup. Secondary setup uses the configured caps: allow space for transient setup buses alongside live ones. With a live setup bus or explicit realtime map, all workers initialize before binding/readiness; errors fail startup and the shared initialization deadline is 10 seconds. An empty realtime map opts in when buses are created only in handlers. This does not verify source/endpoint-generation compatibility. Changing limits requires a process restart, not hot reload. Starts an HTTP server on the given port.

This must be called after registering route handlers with get(), post(), put(), delete(), or patch(). The server blocks and serves requests until the process is terminated.

**Parameters:**

- `options` — Optional immutable listener and fixture response policy.
- `port` — The port number to listen on (e.g. 8080)

**Examples:**

```ntnt
listen(8080)  // => Unit  // Start server on port 8080
```

**See also:** `get`, `post`, `put`, `delete`, `patch`, `new_server`

*Since v0.1.0*

---

#### `max`

```ntnt
max(a: Int | Float, b: Int | Float) -> Int | Float
```

Returns the larger of two numbers.

When both arguments are Int, returns Int. If either is Float, returns Float.

**Parameters:**

- `a` — First number
- `b` — Second number

**Examples:**

```ntnt
max(3, 7)  // => 7  // Maximum of two integers
max(2.5, 1.0)  // => 2.5  // Maximum of two floats
```

**Errors:**

- **TypeError**: max() requires numbers — *Fix: Pass two numbers*

**See also:** `min`, `clamp`, `abs`

*Since v0.1.0*

---

#### `min`

```ntnt
min(a: Int | Float, b: Int | Float) -> Int | Float
```

Returns the smaller of two numbers.

When both arguments are Int, returns Int. If either is Float, returns Float.

**Parameters:**

- `a` — First number
- `b` — Second number

**Examples:**

```ntnt
min(3, 7)  // => 3  // Minimum of two integers
min(2.5, 1.0)  // => 1.0  // Minimum of two floats
```

**Errors:**

- **TypeError**: min() requires numbers — *Fix: Pass two numbers*

**See also:** `max`, `clamp`, `abs`

*Since v0.1.0*

---

#### `new_server`

```ntnt
new_server() -> Unit
```

Resets the server, clearing all registered routes.

Call this before re-registering routes if you need to rebuild the server configuration. Useful in hot-reload scenarios.

**Examples:**

```ntnt
new_server()  // => Unit  // Clear all routes and start fresh
```

**See also:** `listen`, `get`, `post`, `put`, `delete`, `patch`

*Since v0.2.0*

---

#### `on_shutdown`

```ntnt
on_shutdown(handler: Function) -> Unit
```

Register a function to run when the server shuts down.

The handler is called during graceful shutdown (e.g. SIGINT/Ctrl+C). Use for cleanup: closing database connections, flushing logs, etc. Multiple handlers can be registered; they run in registration order. Must be called before `listen()`.

**Parameters:**

- `handler` — A function() -> Unit

**Returns:** Unit

**Examples:**

```ntnt
on_shutdown(fn() { print("Server shutting down...") })  // Register shutdown hook
on_shutdown(fn() { close(db) })  // Close database on shutdown
```

**See also:** `listen`, `on_error`

*Since v0.3.0*

---

#### `patch`

```ntnt
patch(pattern: String, handler: Function, options?: Map<String, Any>) -> Unit
```

Registers a PATCH route handler.

The pattern can include path parameters using {param} syntax. The handler function receives a Request and must return a Response.

**Parameters:**

- `pattern` — The URL pattern to match (e.g. "/users/{id}")
- `handler` — A function(req: Request) -> Response
- `options` — Optional `rate`, `max_body` (bytes or a KB, MB or GB size overriding `NTNT_MAX_BODY_SIZE`), `body` (`"file"` streams to a private file and leaves `req.body` empty) and `before_body` (a function that can refuse the request before its body is read). See `put` for file lifetime.

**Examples:**

```ntnt
patch("/users/{id}", fn(req) { return json(map { "patched": true }) })  // => Unit  // Register partial update route
```

**Errors:**

- **TypeError**: Invalid route options — *Fix: Use the string file for body and a byte count or size such as 64MB for max_body*

**See also:** `get`, `post`, `put`, `delete`, `listen`

*Since v0.1.0*

---

#### `post`

```ntnt
post(pattern: String, handler: Function, options?: Map<String, Any>) -> Unit
```

Registers a POST route handler.

The pattern can include path parameters using {param} syntax. The handler function receives a Request and must return a Response.

**Parameters:**

- `pattern` — The URL pattern to match (e.g. "/users")
- `handler` — A function(req: Request) -> Response
- `options` — Optional `rate`, `max_body` (bytes or a KB, MB or GB size overriding `NTNT_MAX_BODY_SIZE`), `body` (`"file"` streams to a private file and leaves `req.body` empty) and `before_body` (a function that can refuse the request before its body is read). See `put` for file lifetime.

**Examples:**

```ntnt
post("/users", fn(req) { return json(map { "created": true }) })  // => Unit  // Register user creation route
post("/notes", fn(req) { return text(req.body) }, map { "max_body": "4KB" })  // => Unit  // Limit a buffered body
```

**Errors:**

- **TypeError**: Invalid route options — *Fix: Use the string file for body and a byte count or size such as 64MB for max_body*

**See also:** `get`, `put`, `delete`, `patch`, `listen`

*Since v0.1.0*

---

#### `pow`

```ntnt
pow(base: Int | Float, exp: Int | Float) -> Int | Float
```

Raises base to the power of exponent.

Returns Int when both arguments are Int and the exponent is non-negative. Returns Float otherwise.

**Parameters:**

- `base` — The base number
- `exp` — The exponent

**Examples:**

```ntnt
pow(2, 10)  // => 1024  // Integer power
pow(2.0, 0.5)  // => 1.4142135623730951  // Float power (square root)
```

**Errors:**

- **TypeError**: pow() requires numbers — *Fix: Pass two numbers*
- **RuntimeError**: Integer overflow in pow() — *Fix: Pass a Float to get an approximate result*

**See also:** `sqrt`, `abs`

*Since v0.1.0*

---

#### `print`

```ntnt
print(value: Any) -> Unit
```

Prints values to stdout, one per line.

Accepts any value type. Non-string values are automatically converted to their string representation.

**Parameters:**

- `value` — The value to print

**Examples:**

```ntnt
print("hello")  // => Unit  // Prints hello to stdout
print(42)  // => Unit  // Prints 42 to stdout
```

**See also:** `str`, `type`

*Since v0.1.0*

---

#### `push`

```ntnt
push(arr: Array, item: Any) -> Array
```

Appends an item to an array, returns a new array.

Does not mutate the original array. Returns a new array with the item appended at the end.

**Parameters:**

- `arr` — The array to append to
- `item` — The value to append

**Returns:** A new array with the item appended

**Examples:**

```ntnt
push([1, 2], 3)  // => [1, 2, 3]  // Append to array
```

**Errors:**

- **TypeError**: push() requires an array — *Fix: Pass an array as the first argument*

**See also:** `pop`, `concat`

*Since v0.1.0*

---

#### `put`

```ntnt
put(pattern: String, handler: Function, options?: Map<String, Any>) -> Unit
```

Registers a PUT route handler.

The pattern can include path parameters using {param} syntax. The handler function receives a Request and must return a Response.

With `body: "file"`, the server writes the raw bytes to `NTNT_UPLOAD_DIR` (the system temp directory by default) and computes SHA-256 as they arrive. Middleware and the handler receive `req.body_file` with `path`, `size` in bytes and lowercase hex `sha256`. Both `req.body` and `req.body_bytes` are empty. Use `rename` from `std/fs` on the same filesystem to keep the upload. The server removes the temporary path after the handler returns. Route files opt in with `export let body = "file"` or `export let body_put = "file"`. Other values remain application exports. Set limits with `max_body` or `max_body_put`.

**Parameters:**

- `pattern` — The URL pattern to match (e.g. "/users/{id}")
- `handler` — A function(req: Request) -> Response
- `options` — Optional `rate`, `max_body` (bytes or a KB, MB or GB size overriding `NTNT_MAX_BODY_SIZE`), `body` (`"file"` streams to a private file and leaves `req.body` empty) and `before_body` (a function that can refuse the request before its body is read).

**Examples:**

```ntnt
put("/users/{id}", fn(req) { return json(map { "updated": true }) })  // => Unit  // Register user update route
put("/check", fn(req) { return json(map { "sha256": req.body_file["sha256"] }) }, map { "body": "file", "max_body": "64MB" })  // => Unit  // Hash a binary upload and discard it
```

**Errors:**

- **TypeError**: Invalid route options — *Fix: Use the string file for body and a byte count or size such as 64MB for max_body*

**See also:** `get`, `post`, `delete`, `patch`, `listen`

*Since v0.1.0*

---

#### `reduce`

```ntnt
reduce(arr: Array, initial: Any, fn: Function) -> Any
```

Reduce an array to a single value by applying a function cumulatively.

Calls `fn(accumulator, element)` for each element, threading the result as the accumulator for the next call. Returns the final accumulator value.

**Parameters:**

- `arr` — The array to reduce
- `initial` — The initial accumulator value
- `fn` — A function(accumulator, element) -> new_accumulator

**Returns:** The final accumulated value

**Examples:**

```ntnt
reduce([1, 2, 3], 0, fn(acc, x) { acc + x })  // => 6  // Sum an array
reduce(["a", "b", "c"], "", fn(acc, s) { acc + s })  // => "abc"  // Concatenate strings
```

**See also:** `transform`, `filter`, `flat_map`

*Since v0.2.0*

---

#### `render`

```ntnt
render(compiled: Map, data: Map) -> String
```

Render a pre-compiled template with data.

Takes a compiled template handle (from `compile()`) and a data map, returns the rendered HTML string. Automatically reloads the template if the source file has changed since compilation.

Typically used with `html()`: `let tpl = compile("views/page.html")` `return html(render(tpl, map { "title": "Home" }))`

**Parameters:**

- `compiled` — A compiled template handle from compile()
- `data` — A Map of variables available in the template

**Returns:** The rendered HTML string

**Examples:**

```ntnt
render(tpl, map { "title": "Home" })  // => "<html>..."  // Render a compiled template
```

**See also:** `compile`, `template`

*Since v0.3.0*

---

#### `response_headers`

```ntnt
response_headers(headers: Map<String, String>) -> Unit
```

Set default response headers for this listener before listen() or a server block. Explicit response headers win. Repeated calls replace names ignoring case; changes require a restart. Set-Cookie and transport headers are reserved.

**Parameters:**

- `headers` — Header names mapped to ASCII strings without CR or LF (16 KiB total including names and separators).

**Returns:** Unit

**Examples:**

```ntnt
response_headers(map { "X-Robots-Tag": "noindex" })  // Keep staging assets out of search results
response_headers(map { "Permissions-Policy": "camera=()" })  // Set a site policy
```

**Errors:**

- **TypeError**: Invalid header — *Fix: Use legal names and string values; do not set cookies or framing headers*
- **RuntimeError**: Register before listen() — *Fix: Move the call to application setup*

**See also:** `enable_csp`, `listen`

*Since v0.6.8*

---

#### `round`

```ntnt
round(x: Int | Float, decimals?: Int) -> Int | Float
```

Rounds to the nearest integer, or to N decimal places.

With one argument, rounds to the nearest integer and returns Int. With two arguments, rounds to the specified number of decimal places and returns Float.

**Parameters:**

- `x` — The number to round
- `decimals` — Optional number of decimal places (must be non-negative)

**Returns:** Int when called with 1 arg, Float when called with 2 args

**Examples:**

```ntnt
round(3.7)  // => 4  // Round to nearest integer
round(3.14159, 2)  // => 3.14  // Round to 2 decimal places
```

**Errors:**

- **TypeError**: round() requires 1 or 2 arguments — *Fix: Pass 1 or 2 arguments*
- **TypeError**: round() decimal places must be non-negative — *Fix: Use a non-negative integer for decimals*

**See also:** `floor`, `ceil`, `trunc`

*Since v0.1.0*

---

#### `serve_static`

```ntnt
serve_static(prefix: String, directory: String, options?: Map) -> Unit
```

Serve static files from a directory under a URL prefix.

Maps a URL path prefix to a local directory. For example, `serve_static("/assets", "./public")` serves `./public/style.css` at `/assets/style.css`. Relative paths are resolved from the `.tnt` file's location. Must be called before `listen()`.

Sets the MIME type from the file extension. For public folders, text is gzip-compressed. Video (`.mp4`, `.m4v`, `.webm`, `.ogv`, `.mov`) and audio (`.mp3`, `.m4a`, `.aac`, `.flac`, `.ogg`, `.oga`, `.opus`, `.wav`, `.weba`) are never compressed and answer single byte-range requests (`Range`, HTTP 206), which Safari and iOS need to play them. Other files, including formats such as `.mkv`, are sent whole.

Pass `map { "extensions": [...] }` to serve only files whose extension (case-insensitive, no leading dot) is listed; everything else under the prefix, including extensionless files and dotfiles, answers 404. Use it on public asset trees so a stray `.exe`, `.sh` or `.tnt` is never served. Without the option every file in the directory is served, except hidden ones.

Files are public by default: middleware does not run for them. Pass `map { "middleware": true }` to run it first, as it does for a route, so a sign-in check covers the folder. Middleware runs for every name under the prefix, with or without a file. Public folders answer under it only with a longer prefix of their own. These files are sent as `send_file()` sends them: uncompressed, with byte ranges for every type and `Cache-Control: private, no-cache`. Each request takes an interpreter worker while middleware runs and counts toward the rate limit.

**Parameters:**

- `prefix` — The URL path prefix (e.g. "/assets", "/static")
- `directory` — The local directory to serve files from (e.g. "./public")
- `options` — Optional map: `extensions` (Array of served extensions), `middleware` (Bool, default `false`)

**Returns:** Unit

**Examples:**

```ntnt
serve_static("/assets", "./public")  // => Unit  // Serve ./public/ at /assets/
serve_static("/css", "./styles")  // => Unit  // Serve CSS files
serve_static("/assets", "./public", map { "extensions": ["css", "js", "png", "webp", "svg", "woff2", "pdf"] })  // => Unit  // Serve only listed asset types; .sh/.exe/.tnt under ./public answer 404
serve_static("/members", "./members", map { "middleware": true })  // => Unit  // Run middleware, such as a sign-in check, before every file
```

**Errors:**

- **TypeError**: invalid serve_static option: foo — *Fix: Use only the extensions and middleware options*

**Gotchas:**

- Hidden files, such as `.env` or anything under `.git`, answer 404. `.well-known` is served.
- With an allowlist, files without an extension are not served even if they exist.
- Without `"middleware": true`, anyone can fetch any file in the folder, even where middleware checks that path.
- With `"middleware": true`, symbolic links to other files and paths that don't spell the file's real name answer 404, and a public folder around this one doesn't serve its files. Mounting this same folder again under another prefix, without the option, does make it public.
- With `"middleware": true`, hard links are served like any file, so middleware must cover their names too.
- After you protect a folder that was public, purge its files from your CDN. Copies cached before the change stay public.

**See also:** `listen`, `get`, `template`

*Since v0.1.0*

---

#### `sign`

```ntnt
sign(x: Int | Float) -> Int
```

Returns the sign of a number: -1, 0, or 1.

Returns -1 for negative, 0 for zero, 1 for positive. Always returns Int regardless of input type.

**Parameters:**

- `x` — The number to check

**Returns:** -1, 0, or 1

**Examples:**

```ntnt
sign(-42)  // => -1  // Negative number
sign(0)  // => 0  // Zero
sign(7)  // => 1  // Positive number
```

**Errors:**

- **TypeError**: sign() requires a number — *Fix: Pass an Int or Float*

**See also:** `abs`, `clamp`

*Since v0.1.0*

---

#### `sort_desc`

```ntnt
sort_desc(arr: Array, key_or_fn?: String | Function) -> Array
```

Sort an array in descending order.

Like `sort()` but in reverse order. Optionally takes a key string (for sorting maps by field) or a function (for custom sort keys).

**Parameters:**

- `arr` — The array to sort
- `key_or_fn` — Optional: field name string or function(element) -> sort_key

**Returns:** A new array sorted in descending order

**Examples:**

```ntnt
sort_desc([3, 1, 2])  // => [3, 2, 1]  // Sort numbers descending
sort_desc([map { "age": 30 }, map { "age": 20 }], "age")  // => [{ "age": 30 }, { "age": 20 }]  // Sort by field descending
```

**See also:** `sort`, `sort_by`

*Since v0.3.0*

---

#### `sqrt`

```ntnt
sqrt(x: Int | Float) -> Float
```

Returns the square root of a number.

Always returns Float. Negative numbers produce a RuntimeError.

**Parameters:**

- `x` — The number to take the square root of (must be non-negative)

**Returns:** The square root as Float

**Examples:**

```ntnt
sqrt(9)  // => 3.0  // Square root of integer
sqrt(2.0)  // => 1.4142135623730951  // Square root of float
```

**Errors:**

- **RuntimeError**: sqrt() of negative number — *Fix: Ensure the argument is non-negative*
- **TypeError**: sqrt() requires a number — *Fix: Pass an Int or Float*

**See also:** `pow`, `abs`

*Since v0.1.0*

---

#### `str`

```ntnt
str(x: Any) -> String
```

Converts any value to its string representation.

Produces a human-readable string for any value type. Arrays and maps are formatted with brackets/braces.

**Parameters:**

- `x` — The value to convert

**Returns:** The string representation

**Examples:**

```ntnt
str(42)  // => "42"  // Integer to string
str(true)  // => "true"  // Boolean to string
```

**See also:** `int`, `float`, `type`

*Since v0.1.0*

---

#### `template`

```ntnt
template(path: String, data: Map) -> String
```

Load and render an external HTML template with data.

Loads a `.html` template file and renders it using NTNT template syntax. Templates use `{{expr}}` for escaped output, `{{{expr}}}` for raw/unescaped output, explicit `{{#if cond}}...{{/if}}` conditionals, explicit `{{#for item in items}}...{{/for}}` loops, and `{{> partial}}` includes. Mustache-style ambiguous sections such as `{{#key}}...{{/key}}` are not supported; use `#if` or `#for` instead.

Template paths are relative to the `.tnt` file's location. Partials are resolved from the project/script directory in this order: `views/partials/{name}.html`, `views/partials/{name}`, `views/{name}.html`, `{name}.html`, then `{name}`.

Typically used with `html()` from `std/http/server`: `return html(template("views/home.html", map { "title": "Home" }))`

**Parameters:**

- `path` — Path to the template file (e.g. "views/home.html")
- `data` — A Map of variables available in the template

**Returns:** The rendered HTML string

**Examples:**

```ntnt
template("views/home.html", map { "title": "Home" })  // => "<html>..."  // Render a template
template("views/user.html", map { "name": "Alice", "posts": [...] })  // => "<html>..."  // Render with loop data
```

**Gotchas:**

- Use {{expr}} (double braces) for escaped output in external templates; use {{{expr}}} only for trusted raw HTML.
- Use explicit {{#if cond}} and {{#for item in items}} blocks. Ambiguous Mustache-style {{#key}} sections are intentionally unsupported.
- Use \{{ and \}} for literal template delimiters where supported.

**See also:** `serve_static`, `html`, `get`

*Since v0.2.0*

---

#### `transform`

```ntnt
transform(arr: Array, fn: Function) -> Array
```

Apply a function to each element of an array, returning a new array.

Similar to `map` in other languages. The function receives each element and returns the transformed value.

**Parameters:**

- `arr` — The array to transform
- `fn` — A function(element) -> transformed_value

**Returns:** A new array with each element transformed

**Examples:**

```ntnt
transform([1, 2, 3], fn(x) { x * 2 })  // => [2, 4, 6]  // Double each element
transform(["a", "b"], fn(s) { s + "!" })  // => ["a!", "b!"]  // Transform strings
```

**See also:** `filter`, `reduce`, `find`, `flat_map`

*Since v0.2.0*

---

#### `trunc`

```ntnt
trunc(x: Int | Float) -> Int
```

Truncates a number toward zero.

Removes the fractional part, rounding toward zero. Unlike floor(), negative values round toward zero (up). Int values pass through unchanged.

**Parameters:**

- `x` — The number to truncate

**Returns:** The truncated value as Int

**Examples:**

```ntnt
trunc(3.9)  // => 3  // Truncate positive float
trunc(-2.9)  // => -2  // Truncate toward zero (not negative infinity)
```

**Errors:**

- **TypeError**: trunc() requires a number — *Fix: Pass an Int or Float*

**See also:** `floor`, `ceil`, `round`

*Since v0.1.0*

---

#### `type`

```ntnt
type(x: Any) -> String
```

Returns the type name of a value as a string.

Returns one of: "Int", "Float", "String", "Bool", "Array", "Map", "Function", "Unit", or the enum/struct name.

**Parameters:**

- `x` — The value to inspect

**Returns:** The type name as a string

**Examples:**

```ntnt
type(42)  // => "Int"  // Integer type
type("hello")  // => "String"  // String type
```

**See also:** `str`, `len`

*Since v0.1.0*

---

#### `typeof`

```ntnt
typeof(x: Any) -> String
```

Returns the type name of a value as a string.

Alias for `type()` that works in all contexts, including where `type` is parsed as a keyword (type alias declarations). Use `typeof()` for runtime type checking in conditional logic. Returns one of: "Int", "Float", "String", "Bool", "Array", "Map", "Function", "Unit", or the enum/struct name.

**Parameters:**

- `x` — The value to inspect

**Returns:** The type name as a string

**Examples:**

```ntnt
typeof(42)  // => "Int"  // Integer type
typeof("hello")  // => "String"  // String type
typeof(map { "a": 1 })  // => "Map"  // Map type
typeof([1, 2])  // => "Array"  // Array type
```

**See also:** `type`, `str`, `len`

*Since v0.4.0*

---

#### `unwrap`

```ntnt
unwrap(x: Option<Any> | Result<Any, Any>) -> Any
```

Extracts the value from Some or Ok, panics on None or Err.

Use when you are certain the value is present. For safer alternatives, use unwrap_or() or pattern matching with match.

**Parameters:**

- `x` — The Option or Result to unwrap

**Returns:** The contained value

**Examples:**

```ntnt
unwrap(Some(42))  // => 42  // Unwrap Some
unwrap(Ok("data"))  // => "data"  // Unwrap Ok
```

**Errors:**

- **RuntimeError**: Called unwrap() on None — *Fix: Check with is_some() first or use unwrap_or()*
- **RuntimeError**: Called unwrap() on Err(*) — *Fix: Check with is_ok() first or use unwrap_or()*

**Gotchas:**

- Panics at runtime on None or Err. Prefer unwrap_or() or match for safe handling.

**See also:** `unwrap_or`, `is_some`, `is_ok`, `Some`, `Ok`

*Since v0.1.0*

---

#### `unwrap_or`

```ntnt
unwrap_or(x: Option<Any> | Result<Any, Any>, default: Any) -> Any
```

Extracts the value from Some or Ok, returns default on None or Err.

A safe alternative to unwrap() that never panics. Returns the contained value for Some/Ok, or the provided default for None/Err.

**Parameters:**

- `x` — The Option or Result to unwrap
- `default` — The fallback value to use if None or Err

**Returns:** The contained value or the default

**Examples:**

```ntnt
unwrap_or(Some(42), 0)  // => 42  // Unwrap Some with default
unwrap_or(None, 0)  // => 0  // Default returned for None
unwrap_or(Err("fail"), "fallback")  // => "fallback"  // Default returned for Err
```

**See also:** `unwrap`, `is_some`, `is_ok`, `Some`, `Ok`

*Since v0.1.0*

---

#### `use_middleware`

```ntnt
use_middleware(handler: Function) -> Unit
```

Register a middleware function for the HTTP server.

Middleware runs before route handlers on every request. The function receives the request and can modify it, short-circuit with a response, or pass through by returning Unit. Middleware is called in registration order. Must be called before `listen()`.

**Parameters:**

- `handler` — A function(req: Request) -> Response | Unit

**Returns:** Unit

**Examples:**

```ntnt
use_middleware(fn(req) { print("Request: " + req.method + " " + req.path) })  // Logging middleware
```

**See also:** `get`, `post`, `listen`, `enable_cors`

*Since v0.3.0*

---

## std/auth

Full OAuth 2.0 and OIDC authentication with JWT support

```ntnt
import { oauth, oauth_discover, oauth_m2m } from "std/auth"
```

### Functions

| Function | Description |
|----------|-------------|
| [`auth_callback`](#auth_callback) | Handle OAuth callback - exchanges code for tokens, creates session. |
| [`auth_challenge_csrf_field`](#auth_challenge_csrf_field) | Get an HTML hidden input field for the current staged auth challenge CSRF token. |
| [`auth_challenge_csrf_token`](#auth_challenge_csrf_token) | Get the CSRF token bound to the current staged auth challenge. |
| [`auth_health`](#auth_health) | Return auth diagnostics for the built-in `/auth/health` route. |
| [`auth_logout`](#auth_logout) | Handle logout - clears the session and redirects. |
| [`auth_me`](#auth_me) | Return current user as JSON for SPAs. |
| [`auth_start`](#auth_start) | Handle OAuth login start - redirects to the provider's authorization page. |
| [`begin_auth_challenge`](#begin_auth_challenge) | Persist a pending auth challenge and attach the challenge cookie. |
| [`begin_totp_enrollment`](#begin_totp_enrollment) | Start TOTP enrollment for a local identity and return one-time setup material. |
| [`bootstrap_local_user`](#bootstrap_local_user) | Provision an initial local credential record for app setup flows. |
| [`cancel_auth_challenge`](#cancel_auth_challenge) | Cancel the current auth challenge and clear the challenge cookie. |
| [`complete_auth_challenge`](#complete_auth_challenge) | Upgrade the current auth challenge into a full authenticated session. |
| [`confirm_totp_enrollment`](#confirm_totp_enrollment) | Confirm a pending local TOTP enrollment using a code from the authenticator app. |
| [`consume_magic_link`](#consume_magic_link) | Atomically consume a one-time passwordless sign-in token. |
| [`consume_password_reset`](#consume_password_reset) | Consume a one-time password reset token and rotate the local password. |
| [`create_session_from_oauth`](#create_session_from_oauth) | Create a session from OAuth user info and tokens. |
| [`csrf_field`](#csrf_field) | Get an HTML hidden input field with the CSRF token. |
| [`csrf_token`](#csrf_token) | Get the CSRF token for the current session. |
| [`current_auth_challenge`](#current_auth_challenge) | Get the current staged auth challenge from the request. |
| [`current_session`](#current_session) | Get the current session from the request. |
| [`current_user`](#current_user) | Get the current authenticated user from the request. |
| [`enable_auth`](#enable_auth) | Initialize the authentication system with OAuth providers. Pass an empty provider array for local-only auth (passwords, magic links, sessions) without OAuth. Every call form accepts the same option keys. |
| [`get_session`](#get_session) | Get the current session from the request. |
| [`get_user`](#get_user) | Get the current authenticated user from the request. |
| [`has_group`](#has_group) | Check app-owned group IDs from authenticated session data. |
| [`issue_magic_link`](#issue_magic_link) | Issue a one-time passwordless sign-in token for an active local identity. |
| [`issue_password_reset`](#issue_password_reset) | Issue a one-time password reset token for a local identity. |
| [`jwt_decode`](#jwt_decode) | Decode a JWT token WITHOUT verifying the signature. |
| [`jwt_sign`](#jwt_sign) | Create a signed JWT token from claims. |
| [`jwt_verify`](#jwt_verify) | Verify a JWT token and return its claims. |
| [`local_user`](#local_user) | Load a safe local identity payload, including non-secret extension metadata. |
| [`logout_all`](#logout_all) | Log out all sessions for the current user. |
| [`logout_user`](#logout_user) | Log out the current user and return a redirect response. |
| [`magic_link_flow`](#magic_link_flow) | Coordinate a secure email magic-link request and confirmation flow. |
| [`oauth`](#oauth) | Create an OAuth provider configuration. |
| [`oauth_discover`](#oauth_discover) | Create an OAuth provider using OIDC Discovery. |
| [`oauth_exchange`](#oauth_exchange) | Exchange OAuth authorization code for tokens and user info. |
| [`oauth_introspect`](#oauth_introspect) | Introspect a token using the provider's introspection endpoint (RFC 7662). |
| [`oauth_m2m`](#oauth_m2m) | Get an access token using client credentials grant (M2M authentication). |
| [`oauth_refresh`](#oauth_refresh) | Refresh the access token for the current session. |
| [`oauth_start`](#oauth_start) | Generate an OAuth authorization URL for manual flow control. |
| [`oauth_validate`](#oauth_validate) | Verify an issuer-signed JWT access token locally. No key is taken from the token or fetched over the network. |
| [`require_auth`](#require_auth) | Protect routes with the configured auth session. |
| [`reset_totp`](#reset_totp) | Clear a local user's pending or confirmed TOTP enrollment. |
| [`rotate_session`](#rotate_session) | Rotate the current session ID and attach the new auth cookie to a response. |
| [`safe_return_to`](#safe_return_to) | Check a page to send a visitor to after sign-in. |
| [`session_data`](#session_data) | Get custom data stored in the current session. |
| [`sessions_cleanup`](#sessions_cleanup) | Clean up expired sessions, auth challenges, OAuth states, and exchange tokens from the session store. |
| [`set_local_password`](#set_local_password) | Verify the current local credential, rotate the user's password, and clear setup-required local account state. |
| [`set_session`](#set_session) | Replace the current session's custom data. |
| [`sign_in_session`](#sign_in_session) | Persist a request-aware session and attach the auth cookie to an existing response. |
| [`sign_in_url`](#sign_in_url) | Build a sign-in URL that carries the page to return to afterwards. |
| [`sign_out_session`](#sign_out_session) | Revoke the current session and attach a clearing auth cookie to a response. |
| [`totp_qr_svg`](#totp_qr_svg) | Render a TOTP enrollment URI as a local, deterministic QR SVG. |
| [`totp_secret`](#totp_secret) | Generate a new TOTP secret for MFA setup. |
| [`totp_status`](#totp_status) | Read a local user's safe TOTP enrollment status. |
| [`totp_uri`](#totp_uri) | Generate an otpauth:// URI for QR codes. |
| [`update_local_user_metadata`](#update_local_user_metadata) | Merge or replace app-owned local identity metadata and return a safe payload. |
| [`user_sessions`](#user_sessions) | Get all active sessions for the current user. |
| [`validate_csrf`](#validate_csrf) | Validate CSRF token on state-changing requests (POST, PUT, DELETE, PATCH). |
| [`verify_auth_challenge_csrf`](#verify_auth_challenge_csrf) | Verify a submitted CSRF token against the current staged auth challenge. |
| [`verify_csrf`](#verify_csrf) | Verify a CSRF token against the session's token. |
| [`verify_local_password`](#verify_local_password) | Verify a local credential record and return a safe auth user payload. |
| [`verify_local_totp`](#verify_local_totp) | Verify a local user's confirmed TOTP code without exposing the stored secret. |
| [`verify_totp`](#verify_totp) | Verify a TOTP code against a secret. |

#### `auth_callback`

```ntnt
auth_callback(req: Request) -> Response
```

Handle OAuth callback - exchanges code for tokens, creates session.

Use with a route like GET /auth/{provider}/callback. Reads state and code from query params, validates CSRF, exchanges code for tokens, and creates a user session. With `return_to_requested_url`, it then redirects to the page this attempt started from, if any, instead of after_login.

**Parameters:**

- `req` — The HTTP request with query params state and code

**Returns:** Redirect response to after_login URL, or the attempt's requested page, with session cookie

**Examples:**

```ntnt
get("/auth/{provider}/callback", auth_callback)  // Wire up callback route
```

**See also:** `enable_auth`, `auth_start`

*Since v0.3.11*

---

#### `auth_challenge_csrf_field`

```ntnt
auth_challenge_csrf_field(req: Request, kind?: String) -> String
```

Get an HTML hidden input field for the current staged auth challenge CSRF token.

`begin_auth_challenge()` creates a server-side challenge CSRF nonce automatically. Render this helper in pre-session staged forms, then verify the submitted value with `verify_auth_challenge_csrf(req, form["_csrf"], kind)` before mutating credentials, MFA state, or sessions.

**Parameters:**

- `req` — The HTTP request object
- `kind` — Optional challenge kind to require before rendering a field

**Returns:** HTML string like `<input type="hidden" name="_csrf" value="..."/>`, or an empty string when no matching challenge is active

**Examples:**

```ntnt
auth_challenge_csrf_field(req, "local.password_change")  // Render hidden CSRF input for staged password change
```

**See also:** `verify_auth_challenge_csrf`, `auth_challenge_csrf_token`, `csrf_field`

*Since v0.4.9*

---

#### `auth_challenge_csrf_token`

```ntnt
auth_challenge_csrf_token(req: Request, kind?: String) -> Option<String>
```

Get the CSRF token bound to the current staged auth challenge.

Use this only for pre-session staged forms such as first-login password rotation or password -> TOTP verification. Signed-in forms should use `csrf_field(req)` and `verify_csrf(req, token)` instead.

**Parameters:**

- `req` — The HTTP request object
- `kind` — Optional challenge kind to require before returning a token

**Returns:** Option containing the challenge CSRF token, or None when no matching challenge is active

**Examples:**

```ntnt
auth_challenge_csrf_token(req, "local.totp")  // Read staged challenge CSRF token
```

**See also:** `auth_challenge_csrf_field`, `verify_auth_challenge_csrf`, `begin_auth_challenge`

*Since v0.4.9*

---

#### `auth_health`

```ntnt
auth_health(req: Request) -> Response
```

Return auth diagnostics for the built-in `/auth/health` route.

The response includes safe config state, provider posture, cookie/session settings, and warnings for common auth misconfigurations without leaking secrets. In production, this route is disabled unless `health_endpoint: true` is set.

**Parameters:**

- `req` — The current HTTP request object

**Returns:** JSON response with auth diagnostics

**Examples:**

```ntnt
get("/auth/health", auth_health)  // Wire up auth diagnostics
```

**See also:** `enable_auth`, `auth_start`, `auth_callback`

*Since v0.4.9*

---

#### `auth_logout`

```ntnt
auth_logout(req: Request) -> Response
```

Handle logout - clears the session and redirects.

Use with a route like POST /auth/logout. Clears the session cookie and redirects to after_logout URL.

**Parameters:**

- `req` — The HTTP request

**Returns:** Redirect response to after_logout URL

**Examples:**

```ntnt
post("/auth/logout", auth_logout)  // Wire up logout route
```

**See also:** `enable_auth`, `get_user`

*Since v0.3.11*

---

#### `auth_me`

```ntnt
auth_me(req: Request) -> Response
```

Return current user as JSON for SPAs.

Use with a route like GET /auth/me. Returns the current user's session data as JSON, or 401 if not authenticated.

**Parameters:**

- `req` — The HTTP request

**Returns:** JSON response with user data or 401

**Examples:**

```ntnt
get("/auth/me", auth_me)  // Wire up user endpoint
```

**See also:** `get_user`, `enable_auth`

*Since v0.3.11*

---

#### `auth_start`

```ntnt
auth_start(req: Request) -> Response
```

Handle OAuth login start - redirects to the provider's authorization page.

Use with a route like GET /auth/{provider}. Reads the provider name from req.params.provider and generates the OAuth authorization URL with PKCE/nonce. With `return_to_requested_url`, a safe `return_to` query parameter is stored with this attempt's state on the server; the provider never receives it.

**Parameters:**

- `req` — The HTTP request with route param {provider}

**Returns:** Redirect response to OAuth provider

**Examples:**

```ntnt
get("/auth/{provider}", auth_start)  // Wire up login routes
```

**See also:** `enable_auth`, `auth_callback`

*Since v0.3.11*

---

#### `begin_auth_challenge`

```ntnt
begin_auth_challenge(response: Response, challenge: Map) -> Response
```

Persist a pending auth challenge and attach the challenge cookie.

Use this for staged auth flows like MFA verification, first-login setup, or password reset completion. Challenges are separate from full sessions.

**Parameters:**

- `response` — The Response map to attach the challenge cookie to
- `challenge` — Challenge data map, including required `subject_id` and `kind`

**Returns:** Response with a persisted auth challenge and Set-Cookie header

**Examples:**

```ntnt
begin_auth_challenge(redirect("/admin/verify"), map { "subject_id": user.id, "kind": "mfa_pending", "ttl": 1800 })  // Begin a staged auth flow
```

**See also:** `current_auth_challenge`, `complete_auth_challenge`, `cancel_auth_challenge`

*Since v0.4.9*

---

#### `begin_totp_enrollment`

```ntnt
begin_totp_enrollment(identifier: String, options?: Map) -> Result<Map, String>
```

Start TOTP enrollment for a local identity and return one-time setup material.

Generates a new TOTP secret, stores it under std/auth-owned local identity metadata (`auth.totp.pending_secret`), and returns safe status fields plus an `otpauth://` URI for QR-code setup. The raw secret is not returned as a standalone field and is never exposed through `local_user(...)`, `current_user(...)`, or `totp_status(...)`. The setup URI itself is secret-bearing; render it only in the setup response and do not log, cache, or persist it.

**Parameters:**

- `identifier` — The local user identifier. Supported kinds are `email` (default), `phone`, `username`, and `custom`.
- `options` — Optional map with `identifier_kind`, `issuer`, and `label`

**Returns:** Ok(map) with pending TOTP status and setup `uri`; Err(message) on invalid identity/state/storage

**Examples:**

```ntnt
begin_totp_enrollment("admin@example.com", map { "issuer": "Admin" })?  // Create TOTP setup URI
```

**See also:** `confirm_totp_enrollment`, `totp_status`, `verify_local_totp`, `reset_totp`

*Since v0.4.9*

---

#### `bootstrap_local_user`

```ntnt
bootstrap_local_user(identifier: String, password: String, options?: Map) -> Result<Map, String>
```

Provision an initial local credential record for app setup flows.

The helper normalizes the identifier (email by default), rejects an existing local identity with the same normalized identifier, stores an auth-owned local identity plus password credential, and returns the same safe local user payload shape as `verify_local_password(...)`. The bootstrapped account starts in `bootstrap` state with `must_change_password: true` so app-owned setup code can force rotation before granting regular access. It never exposes passwords, password hashes, hash parameters, credentials, secrets, or tokens.

**Parameters:**

- `identifier` — The local setup identifier. Supported kinds are `email` (default), `phone`, `username`, and `custom`.
- `password` — The temporary plaintext password to hash and store
- `options` — Optional map with `identifier_kind` (`"email"`, `"phone"`, `"username"`, or `"custom"`; default `"email"`)

**Returns:** Ok(map) with safe local user fields; Err(message) on duplicate, invalid input, or storage backend failure

**Examples:**

```ntnt
let user = bootstrap_local_user("admin@example.com", setup_password)?  // Provision a first setup user
sign_in_session(redirect("/setup"), req, map { "subject_id": user["subject_id"], "email": user["email"] })  // Sign in the setup user with request-aware session handling
```

**Errors:**

- **RuntimeError**: Auth not initialized — *Fix: Call enable_auth(...) during app startup before bootstrapping local credentials*
- **TypeError**: identifier must be a string — *Fix: Pass the setup email/identifier as a string*

**See also:** `verify_local_password`, `sign_in_session`

*Since v0.4.9*

---

#### `cancel_auth_challenge`

```ntnt
cancel_auth_challenge(response: Response, req: Request) -> Response
```

Cancel the current auth challenge and clear the challenge cookie.

Use this when a staged auth flow is abandoned, fails, or needs to be reset.

**Parameters:**

- `response` — The Response map to attach the clearing cookie to
- `req` — The current HTTP request

**Returns:** Response with the challenge cookie cleared

**Examples:**

```ntnt
cancel_auth_challenge(redirect("/login"), req)  // Cancel staged auth
```

**See also:** `begin_auth_challenge`, `current_auth_challenge`, `complete_auth_challenge`

*Since v0.4.9*

---

#### `complete_auth_challenge`

```ntnt
complete_auth_challenge(response: Response, req: Request, session?: Map, options?: Map) -> Response
```

Upgrade the current auth challenge into a full authenticated session.

This consumes the active challenge, creates a real session, attaches the normal auth cookie, and clears the challenge cookie in the same response.

**Parameters:**

- `response` — The Response map to attach cookies to
- `req` — The current HTTP request
- `session` — Optional session data map merged onto the completed session
- `options` — Optional session options like `session_ttl` and cookie overrides

**Returns:** Response with the auth challenge consumed and the session cookie attached

**Examples:**

```ntnt
complete_auth_challenge(redirect("/admin"), req, map { "claims": app_claims_for_user(user) })  // Upgrade staged auth into a session
```

**See also:** `begin_auth_challenge`, `current_auth_challenge`, `cancel_auth_challenge`, `sign_in_session`

*Since v0.4.9*

---

#### `confirm_totp_enrollment`

```ntnt
confirm_totp_enrollment(identifier: String, code: String, options?: Map) -> Result<Map, String>
```

Confirm a pending local TOTP enrollment using a code from the authenticator app.

Moves `auth.totp.pending_secret` to std/auth-owned confirmed secret metadata only after the submitted code verifies. Returned status is secret-free and safe to use in setup flows.

**Parameters:**

- `identifier` — The local user identifier. Supported kinds are `email` (default), `phone`, `username`, and `custom`.
- `code` — The 6-digit TOTP code from the authenticator app
- `options` — Optional map with `identifier_kind`

**Returns:** Ok(map) with confirmed TOTP status; Err(message) on missing pending setup or invalid code

**Examples:**

```ntnt
confirm_totp_enrollment("admin@example.com", form["code"] ?? "")?  // Finish TOTP setup
```

**See also:** `begin_totp_enrollment`, `verify_local_totp`, `totp_status`, `reset_totp`

*Since v0.4.9*

---

#### `consume_magic_link`

```ntnt
consume_magic_link(token: String) -> Result<Map, String>
```

Atomically consume a one-time passwordless sign-in token.

Missing, malformed, expired, replayed, wrong-verifier, and non-active-identity tokens return the same generic error. Success returns a safe local identity payload; it does not create a session or grant app roles.

**Parameters:**

- `token` — The `selector.verifier` token returned by issue_magic_link(...)

**Returns:** Ok(map) with safe local identity fields, or a generic Err for invalid tokens

**Examples:**

```ntnt
let user = consume_magic_link(form["token"] ?? "")?  // Verify a one-time token before creating an app-owned session
```

**Errors:**

- **RuntimeError**: Magic link verification unavailable — *Fix: Retry after checking the configured auth storage backend*

**See also:** `issue_magic_link`, `sign_in_session`, `local_user`

*Since v0.5.1*

---

#### `consume_password_reset`

```ntnt
consume_password_reset(token: String, new_password: String, options?: Map) -> Result<Map, String>
```

Consume a one-time password reset token and rotate the local password.

Valid tokens are consumed atomically, verified against the stored hash, and then used to replace the local credential, transition the identity to `active`, and clear `must_change_password`. Missing, malformed, expired, replayed, and wrong-verifier tokens all return the same generic error. Returned payloads are safe local auth user maps and never expose password hashes, token hashes, raw token material, credentials, or secrets. Pass `map { "revoke_sessions": true }` to explicitly revoke that local user's existing sessions after a successful reset; by default, existing sessions are left active.

**Parameters:**

- `token` — The `selector.verifier` token returned by `issue_password_reset(...)`
- `new_password` — Replacement plaintext password to hash and store
- `options` — Optional map with `revoke_sessions` (default false)

**Returns:** Ok(map) with safe local user fields and `revoked_sessions`; Err(message) for invalid/expired/replayed tokens or sanitized storage failure

**Examples:**

```ntnt
let user = consume_password_reset(form["token"] ?? "", form["new_password"] ?? "")?  // Finish a password reset without revoking sessions
let user = consume_password_reset(form["token"] ?? "", form["new_password"] ?? "", map { "revoke_sessions": form["logout_all"] == "on" })?  // Finish a reset and explicitly revoke existing sessions from a checkbox
```

**Errors:**

- **RuntimeError**: Password reset verification unavailable — *Fix: Retry after checking the configured auth storage backend*

**See also:** `issue_password_reset`, `verify_local_password`, `logout_all`, `sign_in_session`

*Since v0.4.9*

---

#### `create_session_from_oauth`

```ntnt
create_session_from_oauth(provider_name: String, user_info: Map, tokens?: Map) -> Result<Map, String>
```

Create a session from OAuth user info and tokens.

Use this after oauth_exchange to create a session. Returns the session info and Set-Cookie header value.

**Parameters:**

- `provider_name` — Name of the provider (for user_id prefix)
- `user_info` — User info map from oauth_exchange
- `tokens` — Optional tokens map from oauth_exchange

**Returns:** Ok(map with session_id, user_id, cookie) or Err on failure

**Examples:**

```ntnt
create_session_from_oauth("github", user_info, tokens)  // => Ok({session_id: "...", cookie: "..."})  // Create session
```

**See also:** `oauth_exchange`, `get_session`

*Since v0.3.11*

---

#### `csrf_field`

```ntnt
csrf_field(req: Request) -> String
```

Get an HTML hidden input field with the CSRF token.

Returns a ready-to-use hidden input element for forms. Use this to easily include CSRF protection in your forms without manual formatting.

**Parameters:**

- `req` — The HTTP request object

**Returns:** HTML string like `<input type="hidden" name="_csrf" value="..."/>`

**Examples:**

```ntnt
csrf_field(req)  // Get hidden input for form
```

**See also:** `csrf_token`, `verify_csrf`

*Since v0.3.11*

---

#### `csrf_token`

```ntnt
csrf_token(req: Request) -> Option<String>
```

Get the CSRF token for the current session.

Use this token in forms to protect against Cross-Site Request Forgery. Include the token as a hidden field named "_csrf" and verify it with verify_csrf().

**Parameters:**

- `req` — The HTTP request object

**Returns:** Option containing the CSRF token string, or None if not authenticated

**Examples:**

```ntnt
csrf_token(req)  // Get token for form
```

**See also:** `verify_csrf`, `csrf_field`

*Since v0.3.11*

---

#### `current_auth_challenge`

```ntnt
current_auth_challenge(req: Request) -> Option<AuthChallenge>
```

Get the current staged auth challenge from the request.

Use this during multi-step auth flows like password -> TOTP or first-login setup. Challenges are distinct from authenticated sessions and do not grant protected-route access on their own.

**Parameters:**

- `req` — The HTTP request object

**Returns:** Option containing the active auth challenge or None

**Examples:**

```ntnt
current_auth_challenge(req)  // Read staged auth state
```

**See also:** `begin_auth_challenge`, `complete_auth_challenge`, `cancel_auth_challenge`

*Since v0.4.9*

---

#### `current_session`

```ntnt
current_session(req: Request) -> Option<Session>
```

Get the current session from the request.

Alias for `get_session(req)` with a clearer request-time name for session-driven flows.

**Parameters:**

- `req` — The HTTP request object

**Returns:** Option containing the Session map or None

**Examples:**

```ntnt
current_session(req)  // Read the current session
```

**See also:** `get_session`, `current_user`, `rotate_session`

*Since v0.4.9*

---

#### `current_user`

```ntnt
current_user(req: Request) -> Option<User>
```

Get the current authenticated user from the request.

Alias for `get_user(req)` with a clearer request-time name for login/session flows.

**Parameters:**

- `req` — The HTTP request object

**Returns:** Option containing the User map or None

**Examples:**

```ntnt
current_user(req) otherwise return redirect("/login")  // Require a current user
```

**See also:** `get_user`, `current_session`, `sign_in_session`

*Since v0.4.9*

---

#### `enable_auth`

```ntnt
enable_auth(providers: [Provider], preset_or_options?: String | Map, overrides?: Map) -> Unit
```

Initialize the authentication system with OAuth providers. Pass an empty provider array for local-only auth (passwords, magic links, sessions) without OAuth. Every call form accepts the same option keys.

Stores provider configurations for use by auth handlers. After calling this, you can use auth_start, auth_callback, and auth_logout with routes to enable OAuth login.

Session storage options: "memory" (default), "sqlite:./path.db", "postgres://url", "redis://url", "rediss://url", "valkey://url" or "valkeys://url". A PostgreSQL store connection gets connect_timeout (10 seconds by default) per address for name lookup, TLS and login, as std/db/postgres does. PostgreSQL stores follow the std/db/postgres connect() TLS policy (sslmode honored; without it, verify-full unless every host is local). rediss:// and valkeys:// use TLS verified against the host CA store; redis:// and valkey:// are plaintext. TLS never falls back to plaintext. Redis and Valkey bound lookup and setup together for startup, individual session lookups, session creation and rotation, OAuth state and exchange records, challenge creation, lookup and consumption, and magic-link counters. TLS shares 10 seconds across addresses and uses the first TCP peer. Ordinary plaintext addresses get separate budgets. Each command on these paths gets another 10 seconds through the complete reply. Session listing (user_sessions) and other Redis store operations still bound individual setup waits only. These are not deadlines for the whole request or sign-in flow. With Redis or Valkey, session creation, staged challenges, OAuth state and exchange records require store confirmation. A miss or failed operation does not switch to process memory. After an unconfirmed sign-in, start a new sign-in when the store is available. Built-in presets: "consumer", "admin", "internal", "strict". Supported option keys: session_secret, session_ttl, refresh_ttl, sliding_sessions, refresh_throttle, max_session_ttl, success_url/after_login, failure_url/after_failure, logout_url/after_logout, protected_paths, route_prefix, login_page, login_page_title, login_page_logo_url, login_page_heading, login_page_copy, cookie_name, cookie_secure, cookie_same_site, cookie_http_only, session_store, store_tokens, health_endpoint, return_to_requested_url. When a preset string is used, the overrides map is applied on top of the preset. Set `return_to_requested_url: true` to return signed-out GET and HEAD requests to their original local page after OAuth sign-in. The default is false. Missing or unsafe destinations use `after_login`. Existing PostgreSQL stores need one start with this option as schema owner to add the nullable `auth_oauth_states.return_to` column.

**Parameters:**

- `providers` — Array of provider configs created by oauth() or oauth_discover()
- `preset_or_options` — Optional preset string or options map
- `overrides` — Optional overrides map applied on top of a preset

**Returns:** Unit

**Examples:**

```ntnt
// Initialize auth with GitHub and explicit options
let github = oauth("github", get_env("GITHUB_ID"), get_env("GITHUB_SECRET"))
enable_auth([github], map { "session_secret": "my-secret" })
enable_auth([github], "admin")  // Admin preset
enable_auth([github], "consumer", map { "session_store": "sqlite:./sessions.db" })  // Preset plus overrides
enable_auth([github], map { "after_login": "/", "return_to_requested_url": true })  // Return to the requested page after sign-in
enable_auth([github], map { "session_store": "redis://localhost:6379" })  // Redis sessions
enable_auth([github], map { "session_store": "rediss://:secret@cache.example.com:6380/0" })  // Redis sessions over verified TLS
```

**See also:** `oauth`, `oauth_discover`, `auth_start`

*Since v0.3.11*

---

#### `get_session`

```ntnt
get_session(req: Request) -> Option<Session>
```

Get the current session from the request.

Returns the full session object including user, timestamps, tokens, and custom data.

**Parameters:**

- `req` — The HTTP request object

**Returns:** Option containing the Session map or None

**Examples:**

```ntnt
get_session(req)  // Get full session data
```

**See also:** `get_user`, `logout_user`, `oauth_refresh`

*Since v0.3.11*

---

#### `get_user`

```ntnt
get_user(req: Request) -> Option<User>
```

Get the current authenticated user from the request.

Returns Some(user) if authenticated, None if not. Use with `otherwise` for concise auth checks in handlers.

**Parameters:**

- `req` — The HTTP request object

**Returns:** Option containing the User map or None

**Examples:**

```ntnt
get_user(req) otherwise return redirect("/login")  // Require auth
```

**See also:** `get_session`, `logout_user`

*Since v0.3.11*

---

#### `has_group`

```ntnt
has_group(subject: Request | Session, group_ids: String | [String]) -> Bool
```

Check app-owned group IDs from authenticated session data.

This is a thin authorization helper, not an RBAC system. Apps decide what group IDs mean and attach them during `sign_in_session(...)` as `data.group_ids` or `data.claims.group_ids`. The helper accepts either a request with an auth cookie or a session map from `current_session(req)`.

**Parameters:**

- `subject` — Request or Session map
- `group_ids` — Required group ID or any-of list

**Returns:** true if the active session contains any requested group ID

**Examples:**

```ntnt
has_group(req, "admins")  // Check an API/page request for admin group membership
has_group(current_session(req)?, ["admins", "owners"])  // Check any accepted group
```

**See also:** `require_auth`, `current_session`, `sign_in_session`

*Since v0.4.9*

---

#### `issue_magic_link`

```ntnt
issue_magic_link(identifier: String, options?: Map) -> Result<Map, String>
```

Issue a one-time passwordless sign-in token for an active local identity.

The helper stores only a hashed verifier with an opaque selector. Valid-shaped requests return equivalent token material whether or not an active identity exists; only active identities get a persisted token. Apps own delivery, request throttling, authorization policy, and the final sign_in_session(...) call.

**Parameters:**

- `identifier` — The local user identifier. Email is the default identifier kind.
- `options` — Optional map with `identifier_kind` and `ttl_seconds` (default 900, maximum 3600)

**Returns:** Ok(map) with `status: "accepted"` and, for valid-shaped requests, one-time token material

**Examples:**

```ntnt
let issued = issue_magic_link(form["email"] ?? "")?  // Issue a passwordless sign-in token for out-of-band delivery
```

**Errors:**

- **RuntimeError**: Magic link issuance unavailable — *Fix: Retry after checking the configured auth storage backend*

**See also:** `consume_magic_link`, `sign_in_session`, `local_user`

*Since v0.5.1*

---

#### `issue_password_reset`

```ntnt
issue_password_reset(identifier: String, options?: Map) -> Result<Map, String>
```

Issue a one-time password reset token for a local identity.

The helper normalizes the identifier (email by default), stores only a hashed verifier with an opaque selector, and returns syntactically valid token material for valid-shaped requests so response shape does not reveal account existence. Only resettable local identities have the selector/verifier persisted; dummy token material for missing, disabled, or locked identities later fails with the same generic consume error. Malformed identifiers or non-positive TTLs return a generic accepted payload without token material. Store or send the returned `token` out-of-band; std/auth never stores the raw token.

**Parameters:**

- `identifier` — The local user identifier. Supported kinds are `email` (default), `phone`, `username`, and `custom`.
- `options` — Optional map with `identifier_kind` (`"email"`, `"phone"`, `"username"`, or `"custom"`; default `"email"`) and `ttl_seconds` (default 3600; maximum 86400)

**Returns:** Ok(map) with `status: "accepted"`; syntactically valid reset requests also include `token`, `selector`, `created_at`, and `expires_at` without revealing whether a matching account exists

**Examples:**

```ntnt
let reset = issue_password_reset(form["email"] ?? "")?  // Begin password reset without account enumeration
```

**Errors:**

- **RuntimeError**: Password reset issuance unavailable — *Fix: Retry after checking the configured auth storage backend*

**See also:** `consume_password_reset`, `verify_local_password`, `set_local_password`

*Since v0.4.9*

---

#### `jwt_decode`

```ntnt
jwt_decode(token: String) -> Result<Map, String>
```

Decode a JWT token WITHOUT verifying the signature.

Use this only for debugging or when you need to inspect token contents before verification. Never trust the claims from this function for auth.

**Parameters:**

- `token` — The JWT token string

**Returns:** Result containing map with "header" and "payload" keys, or error

**Examples:**

```ntnt
jwt_decode(token)  // Inspect token without verification
```

**See also:** `jwt_sign`, `jwt_verify`

*Since v0.3.11*

---

#### `jwt_sign`

```ntnt
jwt_sign(claims: Map, secret: String, options?: Map) -> Result<String, String>
```

Create a signed JWT token from claims.

Signs the claims using HS256 algorithm and returns the JWT string. Optional options map can include: exp (expiration as unix timestamp), iat (issued-at, defaults to now), sub (subject), iss (issuer), aud (audience).

**Parameters:**

- `claims` — The payload claims as a map
- `secret` — The signing secret (should be at least 32 bytes)
- `options` — Optional map with exp, iat, sub, iss, aud

**Returns:** Result containing the JWT string, or error message

**Examples:**

```ntnt
jwt_sign(map { "user_id": 123 }, secret)  // Create a token
jwt_sign(map { "user_id": 123 }, secret, map { "exp": now() + 3600 })  // Token with 1hr expiry
```

**See also:** `jwt_verify`, `jwt_decode`

*Since v0.3.11*

---

#### `jwt_verify`

```ntnt
jwt_verify(token: String, secret: String) -> Result<Map, String>
```

Verify a JWT token and return its claims.

Validates the signature and expiration, then returns the claims as a map. Returns Err if the token is invalid, expired, or has wrong signature.

**Parameters:**

- `token` — The JWT token string
- `secret` — The signing secret used to create the token

**Returns:** Result containing the claims map, or error message

**Examples:**

```ntnt
jwt_verify(token, secret)  // Verify and get claims
```

**See also:** `jwt_sign`, `jwt_decode`

*Since v0.3.11*

---

#### `local_user`

```ntnt
local_user(identifier: String, options?: Map) -> Result<Map, String>
```

Load a safe local identity payload, including non-secret extension metadata.

Use this from trusted server-side setup/admin code when an app needs the local identity record and app-owned metadata without verifying a password. Reserved `auth.*` metadata is kept server-side and omitted from the returned payload; use dedicated std/auth helpers for stdlib-managed lifecycle state.

**Parameters:**

- `identifier` — The local user identifier. Supported kinds are `email` (default), `phone`, `username`, and `custom`.
- `options` — Optional map with `identifier_kind` (`"email"`, `"phone"`, `"username"`, or `"custom"`; default `"email"`)

**Returns:** Ok(map) with safe local user fields and `metadata`; Err(message) when missing or unsupported

**Examples:**

```ntnt
let user = local_user("admin@example.com")?  // Load a safe local user payload
```

**See also:** `update_local_user_metadata`, `verify_local_password`

*Since v0.4.9*

---

#### `logout_all`

```ntnt
logout_all(req: Request, keep_current: Bool) -> Result<Int, String>
```

Log out all sessions for the current user.

Deletes all sessions for the user. If keep_current is true, keeps the current session active (useful for "log out everywhere else"). Returns the number of sessions that were deleted.

**Parameters:**

- `req` — The HTTP request object
- `keep_current` — If true, keep the current session active

**Returns:** Result containing number of sessions deleted, or error

**Examples:**

```ntnt
logout_all(req, true)  // Log out everywhere except here
logout_all(req, false)  // Log out from all devices
```

**See also:** `user_sessions`, `logout_user`

*Since v0.3.11*

---

#### `logout_user`

```ntnt
logout_user(req: Request) -> Response
```

Log out the current user and return a redirect response.

Clears the session and returns a redirect to the configured logout_url (default: "/") with the session cookie cleared.

**Parameters:**

- `req` — The HTTP request object

**Returns:** Redirect response with session cookie cleared

**Examples:**

```ntnt
logout_user(req)  // Log out and redirect to home
```

**See also:** `get_user`, `get_session`

*Since v0.3.11*

---

#### `magic_link_flow`

```ntnt
magic_link_flow(req: Request, options: Map) -> Response
```

Coordinate a secure email magic-link request and confirmation flow.

Mount this same helper on your request route and consume route. It owns the default request form, fragment-clearing confirmation page, bounded form parsing, generic request outcomes with optional best-effort padding, token issue/consume ordering, delivery cleanup, storage-backed rate limiting, trusted-origin link construction, and request-aware session creation. The default client budget uses `req.client_ip`, which is the connecting address unless `NTNT_TRUSTED_PROXIES` names the proxy; another header is used only when explicitly named as trusted by an app whose ingress strips spoofed copies. Apps keep authorization policy in the `authorize(identity)` closure. The coordinator forces provider, subject_id, and canonical email from the consumed identity; authorization may add only app-owned session extensions. Set `base_url` to a trusted site origin, or configure SITE_URL; request Host and forwarded headers are not used to build outbound links. `eligible` must return bool or Result<bool>; ambiguous record/map returns are rejected. Public response content and status remain generic. `generic_response_floor_ms` defaults to 0 (no added delay) and accepts non-negative integers. Positive values opt into best-effort timing padding, not a constant-time guarantee. To retain the previous default, explicitly set generic_response_floor_ms: 1200. Delivery callbacks remain synchronous and can exceed the selected floor; zero removes padding, not callback latency. `budget_hint_seconds` is a budget the delivery callback must enforce, not a preemptive runtime timeout.

**Parameters:**

- `req` — The current HTTP request map
- `options` — Map with request_path, consume_path, base_url, success_url, failure_url, eligible, deliver, authorize, and optional rate/session/UI settings

**Returns:** Response for the request, confirmation, or consume step

**Examples:**

```ntnt
magic_link_flow(req, map { "base_url": "https://app.example.com", "eligible": fn(email) { true }, "deliver": fn(message) { deliver_login_email(message) }, "authorize": fn(identity) { Ok(map {}) } })  // => Response  // Coordinate a conventional magic-link flow
magic_link_flow(req, map { "request_path": "/admin/email-login", "consume_path": "/admin/email-login/consume", "base_url": "https://admin.example.com", "success_url": "/admin", "failure_url": "/admin/email-login", "eligible": fn(email) { is_admin_email(email) }, "deliver": fn(message) { deliver_admin_link(message) }, "authorize": fn(identity) { authorize_admin(identity) } })  // => Response  // Keep administrator policy in app callbacks
```

**Errors:**

- **TypeError**: eligible must be a function — *Fix: Pass eligible, deliver, and authorize closures in the options map*

**See also:** `issue_magic_link`, `consume_magic_link`, `sign_in_session`

*Since v0.5.1*

---

#### `oauth`

```ntnt
oauth(provider: String, client_id: String, client_secret?: String, options?: Map) -> Provider
oauth(provider: String, config: Map) -> Provider
```

Create an OAuth provider configuration.

Supports built-in providers (google, github, facebook, microsoft, discord, twitter, linkedin, apple) with sensible defaults, or custom providers with full configuration. Supports OIDC (ID tokens, nonce validation) and PKCE.

Provider map fields accept Some(x) and Ok(x). None omits a field. An Err, a wrong type or a missing scope entry fails validation. Extra authorization parameters are public: never put credentials or protocol fields there.

**Parameters:**

- `provider` — Provider name (e.g., "google", "github") or custom name
- `client_id` — OAuth client ID for a built-in provider
- `client_secret` — Client secret. Pass an empty string before options for a public client.
- `options` — Built-in settings: scopes, use_pkce, access_type, prompt. Other public extensions require plain strings.
- `config` — Custom provider map with client_id, authorize_url, token_url and any public extra_params. No further arguments.

**Returns:** Provider configuration to pass to enable_auth()

**Examples:**

```ntnt
oauth("google", "client_id", "client_secret")  // => Provider  // Google OAuth with defaults
oauth("github", "id", "secret", map { "scopes": ["repo"] })  // => Provider  // GitHub with custom scopes
oauth("google", "id", "secret", map { "use_pkce": true })  // => Provider  // Google with PKCE
```

**See also:** `enable_auth`, `get_user`, `oauth_pkce`

*Since v0.3.11*

---

#### `oauth_discover`

```ntnt
oauth_discover(issuer: String, client_id: String, client_secret?: String, options?: Map) -> Result<Provider, String>
```

Create an OAuth provider using OIDC Discovery.

Fetches the issuer's .well-known/openid-configuration without sending client credentials. The returned provider holds the client secret; do not log it. With a nonempty secret, discovery requires a successful response without redirects, an exact issuer match and HTTPS for the issuer and token endpoint (APP_ENV=development also permits HTTP on loopback).

**Parameters:**

- `issuer` — Trusted OIDC issuer URL from application configuration, never user input.
- `client_id` — OAuth client ID.
- `client_secret` — Optional string. Pass an empty string before options for a public client.
- `options` — Only scopes (array of strings, default openid, email, profile) and use_pkce (Bool, default false). Some and Ok wrap values; None omits a field.

**Returns:** Ok(provider) on success, or Err(message) if discovery fails. Invalid arguments raise an error before the request.

**Examples:**

```ntnt
oauth_discover(issuer, client_id)  // => Ok(Provider)  // Default scopes without a client secret
oauth_discover(issuer, client_id, client_secret)  // => Ok(Provider)  // Confidential client
oauth_discover(issuer, client_id, "", map { "use_pkce": true, "scopes": ["openid", "email"] })  // => Ok(Provider)  // Public client with PKCE
```

**See also:** `oauth`, `enable_auth`

*Since v0.3.11*

---

#### `oauth_exchange`

```ntnt
oauth_exchange(provider: Map, code: String, state: String, redirect_uri: String) -> Result<Map, String>
```

Exchange OAuth authorization code for tokens and user info.

Use this after receiving the callback with code and state parameters. Returns tokens and user info - you decide what to do with them (create session, etc).

**Parameters:**

- `provider` — Provider config from oauth()
- `code` — Authorization code from callback
- `state` — State parameter from callback (for CSRF validation)
- `redirect_uri` — Same redirect_uri used in oauth_start

**Returns:** Ok(map with tokens and user_info) or Err on failure

**Examples:**

```ntnt
oauth_exchange(github, code, state, redirect_uri)  // => Ok({access_token: "...", user_info: {...}})  // Exchange code
```

**See also:** `oauth_start`, `create_session_from_oauth`

*Since v0.3.11*

---

#### `oauth_introspect`

```ntnt
oauth_introspect(introspection_url: String, token: String, client_id: String, client_secret: String) -> Result<Map, String>
```

Introspect a token using the provider's introspection endpoint (RFC 7662).

Calls the authorization server to validate the token. More reliable than local validation but adds network latency.

**Parameters:**

- `introspection_url` — The introspection endpoint URL
- `token` — The token to introspect
- `client_id` — OAuth client ID
- `client_secret` — OAuth client secret

**Returns:** Result containing introspection response or error

**Examples:**

```ntnt
oauth_introspect("https://auth.example.com/introspect", token, "id", "secret")  // Introspect token
```

**See also:** `oauth_validate`

*Since v0.3.11*

---

#### `oauth_m2m`

```ntnt
oauth_m2m(token_url: String, client_id: String, client_secret: String, scopes: [String]) -> Result<Map, String>
```

Get an access token using client credentials grant (M2M authentication).

Used for server-to-server API calls where no user is involved.

**Parameters:**

- `token_url` — The token endpoint URL
- `client_id` — OAuth client ID
- `client_secret` — OAuth client secret
- `scopes` — Array of scopes to request

**Returns:** Result containing token response map or error

**Examples:**

```ntnt
oauth_m2m("https://oauth.example.com/token", "id", "secret", ["api.read"])  // => Ok({access_token: "...", ...})  // Get M2M token
```

**See also:** `oauth`, `oauth_refresh`

*Since v0.3.11*

---

#### `oauth_refresh`

```ntnt
oauth_refresh(req: Request) -> Result<Map, String>
```

Refresh the access token for the current session.

Uses the stored refresh token to get a new access token. Updates the session with new tokens. Requires enable_auth() with store_tokens: true.

**Parameters:**

- `req` — The HTTP request object

**Returns:** Result containing new token info or error

**Examples:**

```ntnt
oauth_refresh(req)  // => Ok({access_token: "...", expires_in: 3600})  // Refresh tokens
```

**See also:** `get_session`, `oauth`

*Since v0.3.11*

---

#### `oauth_start`

```ntnt
oauth_start(provider: Map, redirect_uri: String) -> Result<String, String>
```

Generate an OAuth authorization URL for manual flow control.

Use this when you want to control the OAuth flow manually instead of using auth_start. Returns the authorization URL with state parameter for CSRF protection.

**Parameters:**

- `provider` — Provider config from oauth()
- `redirect_uri` — Your callback URL

**Returns:** Ok(auth_url) to redirect user to, Err on failure

**Examples:**

```ntnt
oauth_start(github, "https://myapp.com/callback")  // => Ok("https://github.com/...")  // Get auth URL
```

**See also:** `oauth_exchange`, `oauth`

*Since v0.3.11*

---

#### `oauth_validate`

```ntnt
oauth_validate(token: String, options: Map) -> Result<Map, String>
```

Verify an issuer-signed JWT access token locally. No key is taken from the token or fetched over the network.

**Parameters:**

- `token` — An at+jwt or application/at+jwt access token, optionally preceded by Bearer
- `options` — Trusted application settings: issuer, audience, public_key (PEM), and algorithm (RS256/384/512, PS256/384/512, ES256/384, or EdDSA)

**Returns:** Verified claims for this issuer and API audience. Check scopes and permissions separately.

**Examples:**

```ntnt
oauth_validate(token, trusted_options)  // Verify an access token using the configured issuer key
oauth_validate(bearer_header, map { "issuer": issuer, "audience": "orders", "algorithm": "RS256", "public_key": issuer_pem })  // Verify the Authorization header for the orders API
```

**Errors:**

- **Err**: Missing verification settings or invalid access token — *Fix: Configure trusted issuer, audience, public_key and algorithm; do not authorize a request on Err*

**See also:** `jwt_decode`, `oauth_introspect`

*Since v0.3.11*

---

#### `require_auth`

```ntnt
require_auth(target?: Request | String | [String]) -> Function | Unit | Response
```

Protect routes with the configured auth session.

Usage patterns:

- `use_middleware(require_auth())` protects every request that reaches that middleware.

- `require_auth("/admin/*")` registers protected path patterns for file-routed apps.

- `require_auth(req)` may be called directly inside custom middleware.

Under the auth route prefix, std/auth's own handlers (login page, OAuth start and callback, logout, health, `auth_me`) stay public; app handlers there are protected like any other route. Paths match as the router matches them, so `//admin` and `/admin/` are both `/admin`.

A browser without a session is redirected to the sign-in page. With `return_to_requested_url`, a GET or HEAD request's page goes along as `return_to`, so signing in returns there (see `sign_in_url`).

Path rules (`require_auth(path)` patterns and `enable_auth()`'s `protected_paths`) are never removed while the server runs: setup that runs again then, in another worker or a development reload, only adds rules. Restart the server to remove one.

**Parameters:**

- `target` — Optional request object, single path pattern, or array of path patterns

**Returns:** Middleware function, Unit for path registration, or a redirect/401 response when called with a request

**Examples:**

```ntnt
use_middleware(require_auth())  // Protect every request
require_auth("/admin/*")  // Protect all admin file routes
```

**See also:** `enable_auth`, `get_user`, `get_session`

*Since v0.4.9*

---

#### `reset_totp`

```ntnt
reset_totp(identifier: String, options?: Map) -> Result<Map, String>
```

Clear a local user's pending or confirmed TOTP enrollment.

Removes only std/auth-owned `auth.totp` metadata and preserves app-owned metadata namespaces.

**Parameters:**

- `identifier` — The local user identifier. Supported kinds are `email` (default), `phone`, `username`, and `custom`.
- `options` — Optional map with `identifier_kind`

**Returns:** Ok(map) with disabled TOTP status; Err(message) on invalid identity/state/storage

**Examples:**

```ntnt
reset_totp("admin@example.com")?  // Remove TOTP enrollment
```

**See also:** `begin_totp_enrollment`, `confirm_totp_enrollment`, `totp_status`

*Since v0.4.9*

---

#### `rotate_session`

```ntnt
rotate_session(response: Response, req: Request, options?: Map) -> Response
```

Rotate the current session ID and attach the new auth cookie to a response.

Use this after privilege changes or sensitive login completion to prevent session fixation while preserving the existing session payload.

**Parameters:**

- `response` — The Response map to attach the rotated cookie to
- `req` — The current HTTP request
- `options` — Optional cookie override keys (`cookie_path`, `cookie_same_site`, `cookie_secure`, `cookie_http_only`, `cookie_max_age`)

**Returns:** Response with the rotated session cookie

**Examples:**

```ntnt
rotate_session(redirect("/admin"), req)  // Rotate session after elevated auth
```

**See also:** `sign_in_session`, `sign_out_session`, `current_session`

*Since v0.4.9*

---

#### `safe_return_to`

```ntnt
safe_return_to(destination: String?) -> Option<String>
```

Check a page to send a visitor to after sign-in.

Accepts a local absolute path with an optional query and fragment, at most 2048 bytes. Rejects auth routes, empty or dot path segments, backslashes in the path, invalid escapes, and non-URL text. Returns the original spelling, never a normalized URL. Custom sign-in and magic-link handlers can use the same check as the built-in OAuth flow.

**Parameters:**

- `destination` — Candidate page, such as a `return_to` form field; None returns None

**Returns:** Some(destination) when it is safe to redirect to, otherwise None

**Examples:**

```ntnt
safe_return_to("/reports/42?view=history")  // => Some("/reports/42?view=history")  // A local page and its query
safe_return_to("//evil.example/")  // => None  // Off-site targets are rejected
sign_in_session(redirect(safe_return_to(form["return_to"] ?? "") ?? "/dashboard"), req, map { "subject_id": user["id"] })  // Finish a custom sign-in on the requested page
```

**Errors:**

- **TypeError**: destination must be a string or None — *Fix: Pass a string or an optional string, such as req.query_params.return_to*

**See also:** `sign_in_url`, `sign_in_session`, `magic_link_flow`

*Since v0.6.9*

---

#### `session_data`

```ntnt
session_data(req: Request) -> Option<Map>
```

Get custom data stored in the current session.

Returns the custom data map stored via set_session, or None if no session or no custom data. Use this to store and retrieve user roles, permissions, preferences, or other application-specific data.

**Parameters:**

- `req` — The HTTP request object

**Returns:** Option containing the custom data Map or None

**Examples:**

```ntnt
session_data(req)  // Get user roles and preferences
```

**See also:** `set_session`, `get_session`, `get_user`

*Since v0.3.11*

---

#### `sessions_cleanup`

```ntnt
sessions_cleanup() -> Result<Int, String>
```

Clean up expired sessions, auth challenges, OAuth states, and exchange tokens from the session store.

Call this periodically (e.g., via a cron job or scheduled task) to remove expired sessions, auth challenges, OAuth states, and exchange tokens from the database. For Redis, these use TTL so they expire automatically, but this will scan for any orphaned entries.

**Returns:** Result containing the number of expired entries removed, or error

**Examples:**

```ntnt
sessions_cleanup()  // Remove expired sessions
```

**See also:** `enable_auth`

*Since v0.3.11*

---

#### `set_local_password`

```ntnt
set_local_password(identifier: String, current_password: String, new_password: String, options?: Map) -> Result<Map, String>
```

Verify the current local credential, rotate the user's password, and clear setup-required local account state.

The helper normalizes the identifier (email by default), loads the auth-owned local identity, writes a replacement password credential, transitions the identity to `active`, clears `must_change_password`, and returns the same safe local user payload shape as `verify_local_password(...)`. It requires the current setup/forced-change password before rotation, then callers can compose the resulting user through request-aware `sign_in_session(...)`. It never exposes passwords, password hashes, hash parameters, credentials, secrets, or tokens.

**Parameters:**

- `identifier` — The local user identifier. Supported kinds are `email` (default), `phone`, `username`, and `custom`.
- `current_password` — The current setup, forced-change, or active local password to verify before rotation
- `new_password` — The replacement plaintext password to hash and store; it must differ from the current password
- `options` — Optional map with `identifier_kind` (`"email"`, `"phone"`, `"username"`, or `"custom"`; default `"email"`)

**Returns:** Ok(map) with safe local user fields; Err(message) on invalid credentials, invalid input, or storage backend failure

**Examples:**

```ntnt
let user = set_local_password(form["email"] ?? "", form["setup_password"] ?? "", form["new_password"] ?? "")?  // Complete local setup by verifying and rotating the bootstrap password
sign_in_session(redirect("/admin"), req, map { "subject_id": user["subject_id"], "email": user["email"] })  // Sign in after setup completion with request-aware session handling
```

**Errors:**

- **RuntimeError**: Auth not initialized — *Fix: Call enable_auth(...) during app startup before rotating local credentials*
- **TypeError**: identifier must be a string — *Fix: Pass the setup email/identifier as a string*

**See also:** `bootstrap_local_user`, `verify_local_password`, `sign_in_session`

*Since v0.4.9*

---

#### `set_session`

```ntnt
set_session(req: Request, data: Map) -> Result<Unit, String>
```

Replace the current session's custom data.

Pass an empty map to clear the data. Some(x) and Ok(x) store x; None stores JSON null. If any field cannot be stored, including a nested Err, secret, function, handle or non-finite number, returns Err and keeps the previous data.

**Parameters:**

- `req` — The HTTP request object
- `data` — The custom data map to store

**Returns:** Result indicating success or error message

**Examples:**

```ntnt
set_session(req, map { "roles": ["admin"], "theme": "dark" })  // Store user preferences
```

**See also:** `session_data`, `get_session`

*Since v0.3.11*

---

#### `sign_in_session`

```ntnt
sign_in_session(response: Response, req: Request, session: Map, options?: Map) -> Response
```

Persist a request-aware session and attach the auth cookie to an existing response.

Use this after password, magic-link, or other non-OAuth login flows. The request argument lets `std/auth` rotate/migrate any existing session and capture the same device/IP/user-agent metadata used by OAuth callbacks. If an existing session for the same user is rotated and the new session has no explicit `claims`/`data`, its session data is preserved. Cross-user sign-in always starts with only the provided session data. Migration note for 0.4.9 pre-release callers: the old `sign_in_session(response, session, options?)` shape is intentionally not supported; pass the current request as the second argument so metadata and session rotation are not silently skipped. The session map must include `subject_id`, and may optionally include `provider`, `email`, `name`, `picture`, `claims`, `data`, or `raw`.

**Parameters:**

- `response` — The Response map to attach the session cookie to
- `req` — The current HTTP request
- `session` — Session data map, including required `subject_id`
- `options` — Optional map with `session_ttl` and cookie override keys (`cookie_path`, `cookie_same_site`, `cookie_secure`, `cookie_http_only`, `cookie_max_age`)

**Returns:** Response with a persisted session and Set-Cookie header

**Examples:**

```ntnt
sign_in_session(redirect("/admin"), req, map { "subject_id": user.id, "claims": app_claims_for_user(user) })  // Sign in and redirect
```

**Errors:**

- **TypeError**: request must be an HTTP request map — *Fix: Call sign_in_session(response, req, session, options?) from a route handler and pass the current req*

**See also:** `sign_out_session`, `current_session`, `rotate_session`

*Since v0.4.9*

---

#### `sign_in_url`

```ntnt
sign_in_url(destination: Request | String?, path?: String) -> String
```

Build a sign-in URL that carries the page to return to afterwards.

For a GET or HEAD request, carry the original path and query. On a custom login page, pass the received `return_to` string instead. The URL defaults to the auth route prefix. Without `return_to_requested_url` or a safe destination, returns the sign-in path unchanged.

**Parameters:**

- `destination` — The current request, or a destination string or optional string (such as safe_return_to's result); None for no destination
- `path` — Local route to send the visitor to for signing in (default: the auth route prefix)

**Returns:** The sign-in URL

**Examples:**

```ntnt
redirect(sign_in_url(req))  // => Response  // Custom guard: send a signed-out visitor to the built-in sign-in page
sign_in_url(req.query_params.return_to, "/auth/google")  // => "/auth/google?return_to=/reports/42%3Fview%3Dhistory"  // Custom sign-in page: forward the destination to a provider
```

**Errors:**

- **TypeError**: path must be a local path — *Fix: Pass a path on this site, such as /login*

**See also:** `safe_return_to`, `require_auth`, `enable_auth`

*Since v0.6.9*

---

#### `sign_out_session`

```ntnt
sign_out_session(response: Response, req: Request, options?: Map) -> Response
```

Revoke the current session and attach a clearing auth cookie to a response.

Use this when your app wants logout behavior without being forced into the built-in redirect handler.

**Parameters:**

- `response` — The Response map to attach the clearing cookie to
- `req` — The current HTTP request
- `options` — Optional cookie override keys (`cookie_path`, `cookie_same_site`, `cookie_secure`, `cookie_http_only`)

**Returns:** Response with the auth cookie cleared

**Examples:**

```ntnt
sign_out_session(redirect("/login"), req)  // Sign out and redirect
```

**See also:** `sign_in_session`, `rotate_session`, `current_user`

*Since v0.4.9*

---

#### `totp_qr_svg`

```ntnt
totp_qr_svg(uri: String) -> Result<String, String>
```

Render a TOTP enrollment URI as a local, deterministic QR SVG.

No auth initialization, network, or files are required. Uses black on white, Q-level error correction and a four-module quiet zone. Encodes the original URI bytes, with no URI, label or secret in XML text or metadata. The QR is still secret-bearing: show only during enrollment; never log, cache or send it to a third-party QR service. Keep the quiet zone when resizing the SVG.

**Parameters:**

- `uri` — Valid otpauth://totp/ URI from begin_totp_enrollment or totp_uri; at most 2048 UTF-8 bytes

**Returns:** Ok(svg), or a secret-free Err for invalid input, length or QR capacity

**Examples:**

```ntnt
totp_qr_svg("otpauth://totp/Admin:user?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Admin")  // => Ok("<svg ...")  // Create enrollment QR locally
```

**See also:** `begin_totp_enrollment`, `totp_uri`, `confirm_totp_enrollment`

---

#### `totp_secret`

```ntnt
totp_secret() -> String
```

Generate a new TOTP secret for MFA setup.

Creates a random base32-encoded secret suitable for TOTP authentication. Use this secret with totp_uri() to generate a QR code for authenticator apps.

**Returns:** Base32-encoded TOTP secret

**Examples:**

```ntnt
totp_secret()  // => "JBSWY3DPEHPK3PXP..."  // Generate secret
```

**See also:** `totp_uri`, `verify_totp`

*Since v0.3.11*

---

#### `totp_status`

```ntnt
totp_status(identifier: String, options?: Map) -> Result<Map, String>
```

Read a local user's safe TOTP enrollment status.

Returns status booleans and display metadata only. It never includes pending or confirmed TOTP secret material.

**Parameters:**

- `identifier` — The local user identifier. Supported kinds are `email` (default), `phone`, `username`, and `custom`.
- `options` — Optional map with `identifier_kind`

**Returns:** Ok(map) with safe TOTP status; Err(message) on invalid identity/storage

**Examples:**

```ntnt
totp_status("admin@example.com")?  // Check whether TOTP is enabled
```

**See also:** `begin_totp_enrollment`, `confirm_totp_enrollment`, `verify_local_totp`, `reset_totp`

*Since v0.4.9*

---

#### `totp_uri`

```ntnt
totp_uri(secret: String, email: String, issuer: String) -> Result<String, String>
```

Generate an otpauth:// URI for QR codes.

Creates a URI that can be encoded as a QR code for authenticator apps like Google Authenticator or Authy. Render it locally with totp_qr_svg().

**Parameters:**

- `secret` — TOTP secret (base32 encoded)
- `email` — User's email for the account label
- `issuer` — App name shown in authenticator

**Returns:** Ok(uri) on success, Err(message) on failure

**Examples:**

```ntnt
totp_uri(secret, "user@example.com", "MyApp")  // => Ok("otpauth://...")  // Get URI for QR
```

**See also:** `totp_secret`, `verify_totp`

*Since v0.3.11*

---

#### `update_local_user_metadata`

```ntnt
update_local_user_metadata(identifier: String, metadata: Map, options?: Map) -> Result<Map, String>
```

Merge or replace app-owned local identity metadata and return a safe payload.

By default this helper performs a top-level merge into `metadata_json` and preserves reserved `auth.*` namespaces for std/auth-managed lifecycle state. Pass `map { "replace": true }` to replace app-visible metadata. Inputs may not write `auth` or `auth.*` keys directly.

**Parameters:**

- `identifier` — The local user identifier. Supported kinds are `email` (default), `phone`, `username`, and `custom`.
- `metadata` — App-owned metadata map to merge or replace
- `options` — Optional map with `identifier_kind` and `replace`

**Returns:** Ok(map) with safe local user fields and metadata; Err(message) on missing user, reserved namespace, or unsupported backend

**Examples:**

```ntnt
update_local_user_metadata(user.email, map { "app": map { "group_ids": ["admins"] } })?  // Attach app authorization context
```

**See also:** `local_user`, `verify_local_password`

*Since v0.4.9*

---

#### `user_sessions`

```ntnt
user_sessions(req: Request) -> Result<Array<SessionInfo>, String>
```

Get all active sessions for the current user.

Returns an array of session info objects, each containing id, provider, device_name (when captured), created_at, expires_at, and is_current (boolean indicating if it's the current session). Sensitive raw hashes are never exposed. Useful for "manage your sessions" UI.

**Parameters:**

- `req` — The HTTP request object

**Returns:** Result containing array of session info, or error

**Examples:**

```ntnt
user_sessions(req)  // List all user's active sessions
```

**See also:** `logout_all`, `get_session`

*Since v0.3.11*

---

#### `validate_csrf`

```ntnt
validate_csrf(req: Request) -> Bool | Map
```

Validate CSRF token on state-changing requests (POST, PUT, DELETE, PATCH).

Compares the CSRF token from the request (form field `_csrf_token` or header `X-CSRF-Token`) against the token stored in the session. Returns `true` if valid. Returns an error response map (403) if invalid, which can be returned directly from a route handler.

The response map counts as yes in a condition, so never write `if !validate_csrf(req)`. Check the type, or use `verify_csrf`, which returns a plain Bool.

Skips validation for: - GET, HEAD, OPTIONS requests (safe methods) - API key auth (Bearer token) — CSRF only applies to cookie-based sessions - Requests with no session (will fail auth check separately)

Usage in middleware: ```ntnt let csrf_ok = validate_csrf(req) if typeof(csrf_ok) == "Map" { return csrf_ok }  // Return 403 response ```

Usage in forms: ```html <input type="hidden" name="_csrf_token" value="{{user.csrf_token}}"> ```

**Parameters:**

- `req` — The HTTP request object

**Returns:** true if valid or safe method; a 403 error response Map if invalid

**Examples:**

```ntnt
validate_csrf(req)  // Check CSRF token on POST
```

**See also:** `get_user`, `get_session`

*Since v0.4.0*

---

#### `verify_auth_challenge_csrf`

```ntnt
verify_auth_challenge_csrf(req: Request, token: String, kind?: String) -> Bool
```

Verify a submitted CSRF token against the current staged auth challenge.

This is for pre-session challenge forms. It validates against the active auth-challenge cookie rather than the authenticated-session cookie used by `verify_csrf()`.

**Parameters:**

- `req` — The HTTP request object
- `token` — The submitted `_csrf` form value
- `kind` — Optional challenge kind to require before accepting the token

**Returns:** true when the token matches the active staged challenge, false otherwise

**Examples:**

```ntnt
verify_auth_challenge_csrf(req, form["_csrf"], "local.totp")  // Validate staged challenge form
```

**See also:** `auth_challenge_csrf_field`, `auth_challenge_csrf_token`, `verify_csrf`

*Since v0.4.9*

---

#### `verify_csrf`

```ntnt
verify_csrf(req: Request, token: String) -> Bool
```

Verify a CSRF token against the session's token.

Returns true if the token matches the session's CSRF token, false otherwise. Use this in POST/PUT/DELETE handlers to validate the "_csrf" form field.

**Parameters:**

- `req` — The HTTP request object
- `token` — The CSRF token from the form submission

**Returns:** true if valid, false if invalid or not authenticated

**Examples:**

```ntnt
verify_csrf(req, form["_csrf"])  // Validate form submission
```

**See also:** `csrf_token`, `csrf_field`

*Since v0.3.11*

---

#### `verify_local_password`

```ntnt
verify_local_password(identifier: String, password: String, options?: Map) -> Result<Map, String>
```

Verify a local credential record and return a safe auth user payload.

The helper normalizes the identifier (email by default), loads the auth-owned local identity and credential secret, verifies the password hash, and returns a map suitable for app-specific session claim derivation and `sign_in_session(...)`. It never exposes password hashes or hash parameters. Missing identities, missing credential secrets, bad passwords, disabled accounts, and locked accounts all return the same invalid-credentials error to avoid account-state or identity enumeration. Corrupted or unsupported stored hashes return a generic operational auth error without backend parser details after running the same dummy verification work used for absent credentials. Bootstrap, pending-setup, and password-change-required identities can verify credentials, but the returned payload forces `must_change_password: true` so callers do not accidentally treat setup-required accounts as fully active sessions.

**Parameters:**

- `identifier` — The local login identifier. Email is the default identifier kind.
- `password` — The plaintext password from the login form
- `options` — Optional map with `identifier_kind` (`"email"`, `"phone"`, `"username"`, or `"custom"`; default `"email"`)

**Returns:** Ok(map) with `subject_id`, `provider`, identifier fields, account `state`, and password-change metadata; Err(message) on invalid credentials or operational credential errors

**Examples:**

```ntnt
let verified = verify_local_password(form["email"] ?? "", form["password"] ?? "")?  // Verify email/password credentials
sign_in_session(redirect("/admin"), req, map { "subject_id": verified["subject_id"], "email": verified["email"] })  // Complete request-aware local sign-in after verification
```

**Errors:**

- **RuntimeError**: Auth not initialized — *Fix: Call enable_auth(...) during app startup before verifying local credentials*
- **TypeError**: identifier must be a string — *Fix: Pass the submitted email/identifier as a string*

**See also:** `sign_in_session`, `current_session`

*Since v0.4.9*

---

#### `verify_local_totp`

```ntnt
verify_local_totp(identifier: String, code: String, options?: Map) -> Result<Map, String>
```

Verify a local user's confirmed TOTP code without exposing the stored secret.

Use after `verify_local_password(...)` in staged login flows. Apps should keep the user in an auth challenge until this helper succeeds, then complete the challenge with `complete_auth_challenge(...)` or sign in through `sign_in_session(...)`. Pair TOTP endpoints with app rate limiting/backoff; this helper verifies codes but does not own account lockout policy.

**Parameters:**

- `identifier` — The local user identifier. Supported kinds are `email` (default), `phone`, `username`, and `custom`.
- `code` — The 6-digit TOTP code from the authenticator app
- `options` — Optional map with `identifier_kind`

**Returns:** Ok(map) with `verified: true` and safe TOTP status; Err(message) on invalid code or unavailable TOTP

**Examples:**

```ntnt
verify_local_totp("admin@example.com", form["code"] ?? "")?  // Verify second factor
```

**See also:** `begin_auth_challenge`, `complete_auth_challenge`, `totp_status`

*Since v0.4.9*

---

#### `verify_totp`

```ntnt
verify_totp(secret: String, code: String) -> Bool
```

Verify a TOTP code against a secret.

Checks if the provided 6-digit code is valid for the given secret. Allows for 30-second time window drift.

**Parameters:**

- `secret` — TOTP secret (base32 encoded)
- `code` — 6-digit code from authenticator app

**Returns:** true if code is valid, false otherwise

**Examples:**

```ntnt
verify_totp(secret, "123456")  // => true  // Verify 2FA code
```

**See also:** `totp_secret`, `totp_uri`

*Since v0.3.11*

---

## std/collections

Higher-order collection operations: transform, filter, reduce, sort, and group

```ntnt
import { push, pop, first } from "std/collections"
```

### Functions

| Function | Description |
|----------|-------------|
| [`concat`](#concat) | Concatenates two arrays into a new array. |
| [`entries`](#entries) | Returns an array of {key, value} maps from the map. |
| [`first`](#first) | Returns the first element of an array. |
| [`get_index`](#get_index) | Gets an element from an array by index with safe access. |
| [`get_key`](#get_key) | Gets a value from a map by key with safe access. |
| [`get_or`](#get_or) | Gets a value from a map by key, returning a default if the key is missing. |
| [`has_key`](#has_key) | Returns true if the map contains the specified key. |
| [`has_value`](#has_value) | Deprecated: use includes() instead. Alias for backward compatibility. |
| [`includes`](#includes) | Returns true if the array includes the specified value (deep equality). |
| [`is_empty`](#is_empty) | Returns true if the array or string is empty. |
| [`keys`](#keys) | Returns an array of all keys in the map. |
| [`last`](#last) | Returns the last element of an array. |
| [`merge`](#merge) | Shallow-merges two maps. Values from map2 win on key conflicts. |
| [`paginate`](#paginate) | Pagination math for list views: offset, limit, page counts, and flags. |
| [`pop`](#pop) | Returns a tuple of [new array without last element, popped element as Option]. |
| [`push`](#push) | Returns a new array with the item appended. |
| [`reverse`](#reverse) | Returns a new array with elements in reverse order. |
| [`slice`](#slice) | Extracts a section of an array from start to end (exclusive). |
| [`sort`](#sort) | Returns a new array with elements in sorted order. |
| [`sort_by`](#sort_by) | Returns a new array sorted by a custom comparator. |
| [`values`](#values) | Returns an array of all values in the map. |

#### `concat`

```ntnt
concat(arr1: Array, arr2: Array) -> Array
```

Concatenates two arrays into a new array.

Does not mutate either input array. Returns a new array containing all elements of arr1 followed by all elements of arr2.

**Parameters:**

- `arr1` — The first array
- `arr2` — The second array to append

**Returns:** A new array containing elements from both arrays

**Examples:**

```ntnt
concat([1, 2], [3, 4])  // => [1, 2, 3, 4]  // Concatenate two arrays
```

**Errors:**

- **TypeError**: concat() requires two arrays — *Fix: Ensure both arguments are arrays*

**See also:** `push`, `slice`, `reverse`

*Since v0.1.0*

---

#### `entries`

```ntnt
entries(m: Map) -> Array<Map>
```

Returns an array of {key, value} maps from the map.

Each entry is a map with a "key" field (the string key) and a "value" field (the corresponding value). Access them as entry["key"] and entry["value"].

**Parameters:**

- `m` — The source map

**Returns:** An array of maps, each with "key" and "value" fields

**Examples:**

```ntnt
entries(map { "a": 1 })  // => [map { "key": "a", "value": 1 }]  // Get map entries as {key, value} maps
```

**Errors:**

- **TypeError**: entries() requires a map — *Fix: Ensure argument is a map*

**See also:** `keys`, `values`, `has_key`, `get_key`

*Since v0.1.0*

---

#### `first`

```ntnt
first(arr: Array, default?: Any) -> Option<Any> | Any
```

Returns the first element of an array.

Without a default, returns Option: Some(value) if the array is non-empty, None if empty. With a default, returns the first element directly or the default value if the array is empty.

**Parameters:**

- `arr` — The source array
- `default` — (optional) Value to return if the array is empty

**Returns:** The first element as Option, or the value/default directly

**Examples:**

```ntnt
first([1, 2, 3])  // => Some(1)  // First element wrapped in Option
first([], 0)  // => 0  // Default returned for empty array
```

**Errors:**

- **TypeError**: first() requires an array as first argument — *Fix: Ensure first argument is an array*

**See also:** `last`, `push`, `pop`, `slice`

*Since v0.1.0*

---

#### `get_index`

```ntnt
get_index(arr: Array, index: Int, default?: Any) -> Option<Any> | Any
```

Gets an element from an array by index with safe access.

Without a default, returns Option: Some(value) if the index is valid, None if out of bounds. With a default, returns the element directly or the default value if the index is out of bounds. Supports negative indexing: -1 is the last element, -2 is second-to-last, etc.

**Parameters:**

- `arr` — The source array
- `index` — The index to access (supports negative indexing)
- `default` — (optional) Value to return if the index is out of bounds

**Returns:** The element as Option, or the value/default directly

**Examples:**

```ntnt
get_index([10, 20, 30], 1)  // => Some(20)  // Index found, wrapped in Option
get_index([10, 20, 30], 5)  // => None  // Out of bounds returns None
get_index([10, 20, 30], 1, 0)  // => 20  // With default, returns value directly
get_index([10, 20, 30], 5, 0)  // => 0  // Out of bounds returns default
get_index([10, 20, 30], -1)  // => Some(30)  // Negative index from end
```

**Errors:**

- **TypeError**: get_index() requires an array and integer index — *Fix: Pass an array and an integer index*

**See also:** `first`, `last`, `get_key`, `slice`

*Since v0.4.0*

---

#### `get_key`

```ntnt
get_key(m: Map, key: String, default?: Any) -> Option<Any> | Any
```

Gets a value from a map by key with safe access.

Without a default, returns Option: Some(value) if the key exists, None if missing. With a default, returns the value directly or the default value if the key is not found.

**Parameters:**

- `m` — The source map
- `key` — The key to look up
- `default` — (optional) Value to return if the key is not found

**Returns:** The value as Option, or the value/default directly

**Examples:**

```ntnt
get_key(map { "a": 1 }, "a")  // => Some(1)  // Key found, wrapped in Option
get_key(map { "a": 1 }, "b", 0)  // => 0  // Key missing, default returned
```

**Errors:**

- **TypeError**: get_key() requires a map and string key — *Fix: Pass a map and a string key*

**See also:** `has_key`, `keys`, `values`, `entries`

*Since v0.1.0*

---

#### `get_or`

```ntnt
get_or(m: Map, key: String, default: Any) -> Any
```

Gets a value from a map by key, returning a default if the key is missing.

Unlike get_key which returns an Option, get_or always returns a plain value. If the key exists, returns its value. If not, returns the default.

**Parameters:**

- `m` — The source map
- `key` — The key to look up
- `default` — The value to return if the key is not found

**Returns:** The value for the key, or the default

**Examples:**

```ntnt
get_or(map { "name": "Alice" }, "name", "Anonymous")  // => "Alice"  // Key exists
get_or(map { "name": "Alice" }, "age", 0)  // => 0  // Key missing, returns default
```

**Errors:**

- **TypeError**: get_or() requires a map, string key, and default value — *Fix: Pass a map, string key, and default value*

**See also:** `get_key`, `has_key`, `merge`, `keys`

*Since v0.3.13*

---

#### `has_key`

```ntnt
has_key(m: Map, key: String) -> Bool
```

Returns true if the map contains the specified key.

**Parameters:**

- `m` — The map to search
- `key` — The key to look for

**Returns:** true if the key exists in the map, false otherwise

**Examples:**

```ntnt
has_key(map { "a": 1 }, "a")  // => true  // Key exists
has_key(map { "a": 1 }, "b")  // => false  // Key does not exist
```

**Errors:**

- **TypeError**: has_key() requires a map and string key — *Fix: Pass a map and a string key*

**See also:** `get_key`, `keys`, `values`, `entries`

*Since v0.1.0*

---

#### `has_value`

```ntnt
has_value(arr: Array, value: Any) -> Bool
```

Deprecated: use includes() instead. Alias for backward compatibility.

**Parameters:**

- `arr` — The array to search
- `value` — The value to look for

**Returns:** true if the value is found in the array, false otherwise

**Examples:**

```ntnt
has_value([1, 2, 3], 2)  // => true  // Deprecated alias for includes
```

**See also:** `includes`

*Since v0.4.0*

---

#### `includes`

```ntnt
includes(arr: Array, value: Any) -> Bool
```

Returns true if the array includes the specified value (deep equality).

Iterates through the array and checks each element for equality with the given value. Supports all value types including nested arrays and enums. Named `includes` (not `contains`) to avoid collision with contains() in std/string which checks substrings. Follows JavaScript convention.

**Parameters:**

- `arr` — The array to search
- `value` — The value to look for

**Returns:** true if the value is found in the array, false otherwise

**Examples:**

```ntnt
includes(["red", "green", "blue"], "green")  // => true  // Value found
includes([1, 2, 3], 5)  // => false  // Value not found
```

**Errors:**

- **TypeError**: includes() requires an array as first argument — *Fix: Ensure first argument is an array*

**See also:** `has_key`, `first`, `last`, `is_empty`

*Since v0.4.0*

---

#### `is_empty`

```ntnt
is_empty(x: Array | String) -> Bool
```

Returns true if the array or string is empty.

Works with both Array and String types. For arrays, checks if the length is zero. For strings, checks if the string has no characters.

**Parameters:**

- `x` — An array or string to check

**Returns:** true if the collection has no elements/characters, false otherwise

**Examples:**

```ntnt
is_empty([])  // => true  // Empty array
is_empty([1])  // => false  // Non-empty array
is_empty("")  // => true  // Empty string
```

**Errors:**

- **TypeError**: is_empty() requires array or string — *Fix: Pass an array or string*

*Since v0.1.0*

---

#### `keys`

```ntnt
keys(m: Map) -> Array<String>
```

Returns an array of all keys in the map.

The order of keys is not guaranteed to be consistent.

**Parameters:**

- `m` — The source map

**Returns:** An array of string keys

**Examples:**

```ntnt
keys(map { "a": 1, "b": 2 })  // => ["a", "b"]  // Get map keys
```

**Errors:**

- **TypeError**: keys() requires a map — *Fix: Ensure argument is a map*

**See also:** `values`, `entries`, `has_key`, `get_key`

*Since v0.1.0*

---

#### `last`

```ntnt
last(arr: Array, default?: Any) -> Option<Any> | Any
```

Returns the last element of an array.

Without a default, returns Option: Some(value) if the array is non-empty, None if empty. With a default, returns the last element directly or the default value if the array is empty.

**Parameters:**

- `arr` — The source array
- `default` — (optional) Value to return if the array is empty

**Returns:** The last element as Option, or the value/default directly

**Examples:**

```ntnt
last([1, 2, 3])  // => Some(3)  // Last element wrapped in Option
last([], 0)  // => 0  // Default returned for empty array
```

**Errors:**

- **TypeError**: last() requires an array as first argument — *Fix: Ensure first argument is an array*

**See also:** `first`, `push`, `pop`, `slice`

*Since v0.1.0*

---

#### `merge`

```ntnt
merge(map1: Map, map2: Map) -> Map
```

Shallow-merges two maps. Values from map2 win on key conflicts.

Returns a new map containing all key-value pairs from both maps. If both maps contain the same key, the value from map2 is used.

**Parameters:**

- `map1` — The base map
- `map2` — The map whose values take priority on conflict

**Returns:** A new map with merged key-value pairs

**Examples:**

```ntnt
merge(map { "a": 1, "b": 2 }, map { "b": 3, "c": 4 })  // => map { "a": 1, "b": 3, "c": 4 }  // Merge with conflict resolution
```

**Errors:**

- **TypeError**: merge() requires two maps — *Fix: Ensure both arguments are maps*

**See also:** `get_key`, `get_or`, `has_key`, `keys`, `values`

*Since v0.3.13*

---

#### `paginate`

```ntnt
paginate(total_items: Int, page: Int, per_page: Int) -> Map<String, Any>
```

Pagination math for list views: offset, limit, page counts, and flags.

Returns map { "offset", "limit", "page", "per_page", "total_items", "total_pages", "has_next", "has_prev" }. The requested page is clamped into [1, total_pages] (an empty list yields page 1 of 1 with offset 0), so out-of-range requests never produce a negative offset.

**Parameters:**

- `total_items` — Total number of items across all pages.
- `page` — Requested 1-based page number (clamped).
- `per_page` — Items per page (must be >= 1).

**Returns:** Pagination map ready for SQL OFFSET/LIMIT and template links.

**Examples:**

```ntnt
paginate(45, 3, 10)  // => map { "offset": 20, "limit": 10, "page": 3, "per_page": 10, "total_items": 45, "total_pages": 5, "has_next": true, "has_prev": true }  // Middle page
paginate(45, 99, 10)  // => map { "offset": 40, "limit": 10, "page": 5, "per_page": 10, "total_items": 45, "total_pages": 5, "has_next": false, "has_prev": true }  // Out-of-range page clamps to the last
```

**Errors:**

- **TypeError**: per_page must be at least 1 — *Fix: Pass a positive page size*

**See also:** `slice`, `len`

*Since v0.4.12*

---

#### `pop`

```ntnt
pop(arr: Array) -> Array<[Array, Option<Any>]>
```

Returns a tuple of [new array without last element, popped element as Option].

Does not mutate the original array. Returns a two-element array where the first element is the new array and the second is the popped value wrapped in an Option (Some(value) if the array was non-empty, None if empty).

**Parameters:**

- `arr` — The source array

**Returns:** A two-element array: [remaining array, Option of popped element]

**Examples:**

```ntnt
pop([1, 2, 3])  // => [[1, 2], Some(3)]  // Pop last element from array
```

**Errors:**

- **TypeError**: pop() requires an array — *Fix: Ensure argument is an array*

**See also:** `push`, `first`, `last`, `slice`

*Since v0.1.0*

---

#### `push`

```ntnt
push(arr: Array, item: Any) -> Array
```

Returns a new array with the item appended.

Does not mutate the original array. The new element is added at the end of the returned array.

**Parameters:**

- `arr` — The source array
- `item` — The element to append

**Returns:** A new array containing all original elements plus the new item

**Examples:**

```ntnt
push([1, 2], 3)  // => [1, 2, 3]  // Append element to array
```

**Errors:**

- **TypeError**: push() requires an array — *Fix: Ensure first argument is an array*

**See also:** `pop`, `concat`, `first`, `last`

*Since v0.1.0*

---

#### `reverse`

```ntnt
reverse(arr: Array) -> Array
```

Returns a new array with elements in reverse order.

Does not mutate the original array.

**Parameters:**

- `arr` — The source array

**Returns:** A new array with elements reversed

**Examples:**

```ntnt
reverse([1, 2, 3])  // => [3, 2, 1]  // Reverse array order
```

**Errors:**

- **TypeError**: reverse() requires an array — *Fix: Ensure argument is an array*

**See also:** `slice`, `concat`, `push`, `first`, `last`

*Since v0.1.0*

---

#### `slice`

```ntnt
slice(arr: Array, start: Int, end: Int) -> Array
```

Extracts a section of an array from start to end (exclusive).

Returns a new array containing elements from index start up to but not including index end. The end index is clamped to the array length.

**Parameters:**

- `arr` — The source array
- `start` — The starting index (inclusive)
- `end` — The ending index (exclusive)

**Returns:** A new array containing the sliced elements

**Examples:**

```ntnt
slice([1, 2, 3, 4], 1, 3)  // => [2, 3]  // Slice from index 1 to 3
```

**Errors:**

- **RuntimeError**: Invalid slice range — *Fix: Ensure start <= end and start <= array length*
- **TypeError**: slice() requires array, int, int — *Fix: Pass an array and two integer indices*

**See also:** `concat`, `reverse`, `first`, `last`

*Since v0.1.0*

---

#### `sort`

```ntnt
sort(arr: Array, key_or_fn?: String | Function) -> Array
```

Returns a new array with elements in sorted order.

Supports arrays of Int, Float, or String. Mixed-type arrays are sorted lexicographically by string representation. When a key string is provided, sorts by that map field. When a function is provided, sorts by the computed key. Does not mutate the original array.

**Parameters:**

- `arr` — The source array
- `key_or_fn` — Optional map field name or function(item) -> key

**Returns:** A new array with elements sorted

**Examples:**

```ntnt
sort([3, 1, 2])  // => [1, 2, 3]  // Sort integers
sort(["b", "a"])  // => ["a", "b"]  // Sort strings
```

**See also:** `reverse`, `sort_by`, `slice`

*Since v0.4.6*

---

#### `sort_by`

```ntnt
sort_by(arr: Array, comparator: Function) -> Array
```

Returns a new array sorted by a custom comparator.

The comparator takes two values and returns an Int: negative = a first, positive = b first, 0 = equal. Does not mutate the original array.

**Parameters:**

- `arr` — The source array
- `comparator` — A function(a, b) -> Int

**Returns:** A new array with elements sorted

**Examples:**

```ntnt
sort_by([3, 1, 2], fn(a, b) { a - b })  // => [1, 2, 3]  // Custom comparator
```

**See also:** `sort`, `reverse`

*Since v0.4.6*

---

#### `values`

```ntnt
values(m: Map) -> Array<Any>
```

Returns an array of all values in the map.

The order of values corresponds to the order of keys, which is not guaranteed to be consistent.

**Parameters:**

- `m` — The source map

**Returns:** An array of map values

**Examples:**

```ntnt
values(map { "a": 1, "b": 2 })  // => [1, 2]  // Get map values
```

**Errors:**

- **TypeError**: values() requires a map — *Fix: Ensure argument is a map*

**See also:** `keys`, `entries`, `has_key`, `get_key`

*Since v0.1.0*

---

## std/concurrent

Structured concurrency: tasks, channels, schedules, and cooperative cancellation

```ntnt
import { channel, send, recv } from "std/concurrent"
```

### Functions

| Function | Description |
|----------|-------------|
| [`after`](#after) | Runs a zero-parameter handler function after a delay. Returns a Task handle. Delay can be milliseconds (Int) or a human-readable string ("5s", "1m", "500ms"). The delay is cancellation-aware. |
| [`await_task`](#await_task) | Blocks until the task completes and consumes its result/error, releasing the serialized payload and heavy registry entry. Returns Ok(value) on success, Err(message) on failure or panic; the delivered value belongs to the caller. A compact consumed record remains for try_await subject to history age/count/byte limits. Invalid, expired or already-consumed handles raise a runtime error. |
| [`broadcast`](#broadcast) | Get or create a named, process-local fan-out bus for Server-Sent Events. |
| [`cancel_schedule`](#cancel_schedule) | Cancels a scheduled task. Sets the cancellation flag and removes from registry. Returns true if the schedule existed, false otherwise. |
| [`cancel_task`](#cancel_task) | Requests cooperative cancellation of a task. Sets the cancellation flag; the task thread will exit at the next yield point (recv, recv_timeout, sleep_ms, or fetch). Does NOT force immediate termination. Returns true if the task existed, false otherwise. |
| [`channel`](#channel) | Creates a new unbounded channel and returns a [sender, receiver] pair. |
| [`close`](#close) | Closes a channel receiver by removing it from the registry. Once removed, future send(tx, ...) returns false (crossbeam Disconnected). recv(rx) immediately returns Unit since the id is no longer found. Returns true if existed, false otherwise. |
| [`gather`](#gather) | Runs tasks at the same time and returns their values in the order given. |
| [`parallel`](#parallel) | Runs all functions concurrently and returns results in input order. The first failure (a crash or a returned Err) cancels the tasks still running and is returned at once. Each result is wrapped in Ok, so a function that returns Ok(x) gives Ok(Ok(x)). Use gather() for plain values. |
| [`publish`](#publish) | Publish a JSON-compatible value to every current subscriber of a bus. |
| [`race`](#race) | Runs all functions concurrently and returns the first successful result. Failed or panicked tasks are skipped; all remaining tasks are cancelled on success. If all tasks fail, returns the last Err result. |
| [`recv`](#recv) | Receives a value from a channel. Blocks until a value is available. Returns Unit if all senders have been dropped (Disconnected) or the receiver was closed. This is a cancellation yield point: a cancelled task will exit here. Single-consumer: the receiver lock is held for the blocking duration. |
| [`recv_timeout`](#recv_timeout) | Receives with timeout. Returns None if timeout expires or all senders disconnected. Loops in ≤100ms slices checking cancellation between iterations. This is a cancellation yield point. |
| [`schedule`](#schedule) | Runs a zero-parameter handler repeatedly at the given interval. Returns a Schedule handle. Interval can be milliseconds (Int) or a string ("5s", "1m"). Zero intervals are rejected. Each tick spawns a thread with catch_unwind; overlap prevention ensures a new tick won't start until the previous one finishes. Panics in tick execution are caught and logged — they don't kill the schedule. The first uncaught contract violation per schedule queues a best-effort stderr warning with its schedule ID and source line when known. Later ticks do not wait for it. |
| [`select`](#select) | Waits for the first available value from any of the given receiver handles. Returns a map with "status": "ok", "channel" (the RxChannel that fired), and "value" (the received value). On timeout: returns {"status": "timeout"}. If all channels are closed/disconnected: returns {"status": "closed"}. All return shapes include a "status" key for consistent pattern matching. This is a cancellation yield point. |
| [`send`](#send) | Sends a value through a channel using the sender handle (first element of channel()). Returns false if the receiver has been closed (crossbeam Disconnected). Serializable types: Int, Float, Bool, String, Array, Map, Struct, Enum. |
| [`sleep_ms`](#sleep_ms) | Pauses execution for the specified number of milliseconds. A task with a pending cancellation exits at a positive sleep_ms() call. Cancelling a sleeping task wakes it without waiting for the sleep to finish. Note: sleep() from std/time is NOT cancellation-aware — use this for spawned tasks. |
| [`spawn`](#spawn) | Spawns a zero-parameter function as a background task. Returns a Task handle. The handler's closure environment is serialized for cross-thread use. Serializable capture types: Int, Float, Bool, String, Array, Map, Struct, Enum. The handler must have zero parameters (including no defaults). |
| [`task_stats`](#task_stats) | Returns six process-local, nonnegative Int accounting fields in constant time: active_tasks, tracked_tasks, retained_results, retained_result_bytes, history_records, history_bytes. No IDs, payloads, errors or captures. active_tasks counts slots reserved against NTNT_MAX_TASKS at registration, including delayed tasks, job workers and unfinished structured children. Completed tasks no longer occupy slots, even before the result is read. tracked_tasks includes running and completed heavy entries (also structured children), excluding compact history. retained_results counts unconsumed public outcomes, including failures/panics, not structured child results. Byte fields use existing estimated serialized/error and compact-history accounting, not process RSS, captures, channels or caller-owned results. Reads do not consume results, refresh inactivity, or trigger eviction; policy cleanup remains the existing reaper/completion/observation behavior. |
| [`thread_count`](#thread_count) | Returns the number of available CPU threads. Useful for sizing parallel work. |
| [`try_await`](#try_await) | Non-blocking peek; does not consume an available result. Enforces retention first, then refreshes available-result inactivity recency. Public results have a one-hour inactivity, 100000-result and 128 MiB estimated-storage budget. Consumed/expired records contain no payload and remain for at most 24 hours after retirement, 100000 records or 64 MiB estimated metadata. NTNT_TASK_REMOVAL_TTL overrides only history age. Pruned handles are unknown; this process-local history disappears on restart. Returns a map with "status" ("running", "completed", "failed", "panicked", "consumed", "expired") and "result" (Ok(value), Err(message), or None if still running/consumed/expired). |
| [`try_recv`](#try_recv) | Non-blocking receive. Returns None if no value is available or all senders disconnected. |

#### `after`

```ntnt
after(delay: Int | String, handler: Function) -> Task
```

Runs a zero-parameter handler function after a delay. Returns a Task handle. Delay can be milliseconds (Int) or a human-readable string ("5s", "1m", "500ms"). The delay is cancellation-aware.

**Parameters:**

- `delay` — Delay in milliseconds (Int) or as a string interval
- `handler` — A zero-parameter function to run after the delay

**Returns:** Task handle

**Examples:**

```ntnt
after(1000, fn() { print("delayed!") })  // Run after 1 second
```

**See also:** `spawn`, `await_task`, `schedule`

*Since v0.4.6*

---

#### `await_task`

```ntnt
await_task(task: Task) -> Result<Any, String>
```

Blocks until the task completes and consumes its result/error, releasing the serialized payload and heavy registry entry. Returns Ok(value) on success, Err(message) on failure or panic; the delivered value belongs to the caller. A compact consumed record remains for try_await subject to history age/count/byte limits. Invalid, expired or already-consumed handles raise a runtime error.

**Parameters:**

- `task` — The task handle from spawn() or after()

**Returns:** Result containing the task's return value or error message

**Examples:**

```ntnt
await_task(task)  // => Ok(42)  // Wait for task result
```

**See also:** `spawn`, `try_await`, `cancel_task`

*Since v0.4.6*

---

#### `broadcast`

```ntnt
broadcast(name: String, options?: Map) -> Broadcast
```

Get or create a named, process-local fan-out bus for Server-Sent Events.

All HTTP workers and in-process tasks share buses by name. The returned handle is the authority to publish and subscribe; a client-supplied string is not. Unused buses are freed. Options: `capacity` (Int 1-1024, default 64) is the number of recent events a slow subscriber may fall behind before it is disconnected. Not shared across OS processes. The process topic limit defaults to 256 and is configurable with listen(..., map { "realtime": ... }).

**Parameters:**

- `name` — 1-128 characters of [A-Za-z0-9._:-]
- `options` — Optional map with `capacity`

**Returns:** A Broadcast handle

**Examples:**

```ntnt
broadcast("metrics")  // => <broadcast metrics>  // Create or get a bus
```

**See also:** `publish`, `sse`

*Since v0.6.0*

---

#### `cancel_schedule`

```ntnt
cancel_schedule(schedule: Schedule) -> Bool
```

Cancels a scheduled task. Sets the cancellation flag and removes from registry. Returns true if the schedule existed, false otherwise.

**Parameters:**

- `schedule` — The schedule handle from schedule()

**Returns:** Bool indicating whether the schedule was cancelled

**Examples:**

```ntnt
cancel_schedule(sched)  // => true  // Cancel a scheduled task
```

**See also:** `schedule`

*Since v0.4.6*

---

#### `cancel_task`

```ntnt
cancel_task(task: Task) -> Bool
```

Requests cooperative cancellation of a task. Sets the cancellation flag; the task thread will exit at the next yield point (recv, recv_timeout, sleep_ms, or fetch). Does NOT force immediate termination. Returns true if the task existed, false otherwise.

**Parameters:**

- `task` — The task handle

**Returns:** Bool indicating whether the cancellation was requested

**Examples:**

```ntnt
cancel_task(task)  // => true  // Cancel a running task
```

**See also:** `spawn`, `await_task`

*Since v0.4.6*

---

#### `channel`

```ntnt
channel() -> [TxChannel, RxChannel]
```

Creates a new unbounded channel and returns a [sender, receiver] pair.

The sender (TxChannel) and receiver (RxChannel) are separate handles — exactly like Rust's own channels. Pass the TxChannel to whoever should send; keep (or pass) the RxChannel to whoever should recv.

Ownership semantics: when ALL TxChannel clones for a channel are dropped (e.g. a spawned task exits before or after calling send()), the receiver automatically sees Disconnected and recv() returns Unit. No sentinel injection required — this is structural, not approximate.

Channels are single-consumer: only one task should call recv() at a time.

**Returns:** Array containing [TxChannel, RxChannel]

**Examples:**

```ntnt
let [tx, rx] = channel()  // Create a channel for inter-task communication
// Pass tx to a spawned task; recv on rx disconnects naturally if task fails
let [tx, rx] = channel()
let task = spawn(fn() { send(tx, "hello") })
let msg = recv(rx)
// => "hello"
```

**See also:** `send`, `recv`, `close`, `select`

*Since v0.4.6*

---

#### `close`

```ntnt
close(rx: RxChannel) -> Bool
```

Closes a channel receiver by removing it from the registry. Once removed, future send(tx, ...) returns false (crossbeam Disconnected). recv(rx) immediately returns Unit since the id is no longer found. Returns true if existed, false otherwise.

**Parameters:**

- `rx` — The RxChannel receiver handle (second element of channel())

**Examples:**

```ntnt
let [tx, rx] = channel()  // Close the receiver end
close(rx)  // => true
```

**See also:** `channel`

*Since v0.4.6*

---

#### `gather`

```ntnt
gather(fns: Array<Function>, options?: Map) -> Array | Err
gather(items: Array, handler: Function, options?: Map) -> Array | Err
```

Runs tasks at the same time and returns their values in the order given.

Pass a list of functions to run each one, or a list of items and a function to run it once for each item. A function that returns Ok(x) gives x. The first published child failure (a crash or a returned Err) wins unless the caller observes cancellation while collecting results, which raises Task cancelled instead. Either event stops waiting tasks from starting. Cancellation cannot undo effects of running tasks. Functions all run together unless "limit" is set. Items run 8 at a time unless "limit" says otherwise. Every task counts toward NTNT_MAX_TASKS.

**Parameters:**

- `fns` — Array of zero-parameter functions to run
- `items` — Array of values to pass to handler, one per task
- `handler` — Function that takes one item
- `options` — Optional map with "limit", how many tasks may run at once

**Returns:** Array of plain values, or a single Err value on first failure

**Examples:**

```ntnt
let [user, orders] = gather([fn() { get_user(id) }, fn() { get_orders(id) }])  // Different tasks at once
gather(urls, fn(url) { fetch(url) }, map { "limit": 5 })  // One task per item, 5 at a time
```

**Errors:**

- **TypeError**: gather() needs a function that takes one item — *Fix: Write gather(items, fn(item) { ... })*

**See also:** `parallel`, `race`, `spawn`, `await_task`

*Since v0.6.13*

---

#### `parallel`

```ntnt
parallel(fns: Array<Function>) -> Array | Err
```

Runs all functions concurrently and returns results in input order. The first failure (a crash or a returned Err) cancels the tasks still running and is returned at once. Each result is wrapped in Ok, so a function that returns Ok(x) gives Ok(Ok(x)). Use gather() for plain values.

**Parameters:**

- `fns` — Array of zero-parameter functions to run

**Returns:** Array of Ok values on success, or a single Err value on first failure

**Examples:**

```ntnt
let [a, b] = parallel([fn() { 1 }, fn() { 2 }])
```

**See also:** `gather`, `race`, `spawn`, `await_task`

*Since v0.4.6*

---

#### `publish`

```ntnt
publish(bus: Broadcast, value: Any, options?: Map) -> Result<Unit, String>
```

Publish a JSON-compatible value to every current subscriber of a bus.

The value is validated and encoded once, then shared by all subscribers. Never waits for clients. Zero subscribers is a successful no-op (no replay is stored). Options: `event` (String) and `id` (String or Int) become SSE `event:`/`id:` fields. Err for Secret values, functions, handles, NaN, an oversized encoded frame (64 KiB default), or an exhausted process payload budget (32 MiB default). Configure these with listen's `realtime` map; limits also apply with zero subscribers and inside concurrent tasks.

**Parameters:**

- `bus` — A Broadcast from broadcast()
- `value` — JSON-compatible data
- `options` — Optional map with `event` and `id`

**Returns:** Ok(()) once queued for subscribers; not proof of delivery

**Examples:**

```ntnt
publish(bus, map { "cpu": 42 }, map { "event": "metrics" })  // => Ok(())  // Publish a named event
```

**See also:** `broadcast`, `sse`

*Since v0.6.0*

---

#### `race`

```ntnt
race(fns: Array<Function>) -> Result<Any, String>
```

Runs all functions concurrently and returns the first successful result. Failed or panicked tasks are skipped; all remaining tasks are cancelled on success. If all tasks fail, returns the last Err result.

**Parameters:**

- `fns` — Array of zero-parameter functions to race

**Returns:** Result value from the first successful task

**Examples:**

```ntnt
race([fn() { primary() }, fn() { fallback() }])
```

**See also:** `parallel`, `spawn`, `await_task`, `try_await`

*Since v0.4.6*

---

#### `recv`

```ntnt
recv(rx: RxChannel) -> Any
```

Receives a value from a channel. Blocks until a value is available. Returns Unit if all senders have been dropped (Disconnected) or the receiver was closed. This is a cancellation yield point: a cancelled task will exit here. Single-consumer: the receiver lock is held for the blocking duration.

**Parameters:**

- `rx` — The RxChannel receiver handle (second element of channel())

**Examples:**

```ntnt
let [tx, rx] = channel()  // Block until a value is received
recv(rx)
```

**See also:** `channel`, `send`, `try_recv`, `recv_timeout`

*Since v0.4.6*

---

#### `recv_timeout`

```ntnt
recv_timeout(rx: RxChannel, millis: Int) -> Option<Any>
```

Receives with timeout. Returns None if timeout expires or all senders disconnected. Loops in ≤100ms slices checking cancellation between iterations. This is a cancellation yield point.

**Parameters:**

- `rx` — The RxChannel receiver handle (second element of channel())
- `millis` — Timeout in milliseconds (negative values clamped to 0)

**Examples:**

```ntnt
let [tx, rx] = channel()  // Wait up to 5 seconds for a value
recv_timeout(rx, 5000)
```

**See also:** `recv`, `try_recv`

*Since v0.4.6*

---

#### `schedule`

```ntnt
schedule(interval: Int | String, handler: Function) -> Schedule
```

Runs a zero-parameter handler repeatedly at the given interval. Returns a Schedule handle. Interval can be milliseconds (Int) or a string ("5s", "1m"). Zero intervals are rejected. Each tick spawns a thread with catch_unwind; overlap prevention ensures a new tick won't start until the previous one finishes. Panics in tick execution are caught and logged — they don't kill the schedule. The first uncaught contract violation per schedule queues a best-effort stderr warning with its schedule ID and source line when known. Later ticks do not wait for it.

**Parameters:**

- `interval` — Interval in milliseconds (Int) or as a string
- `handler` — A zero-parameter function to run on each tick

**Returns:** Schedule handle for use with cancel_schedule

**Examples:**

```ntnt
schedule(5000, fn() { print("tick") })  // Run every 5 seconds
```

**See also:** `cancel_schedule`, `after`

*Since v0.4.6*

---

#### `select`

```ntnt
select(channels: Array<RxChannel>, timeout_ms?: Int | String) -> Map
```

Waits for the first available value from any of the given receiver handles. Returns a map with "status": "ok", "channel" (the RxChannel that fired), and "value" (the received value). On timeout: returns {"status": "timeout"}. If all channels are closed/disconnected: returns {"status": "closed"}. All return shapes include a "status" key for consistent pattern matching. This is a cancellation yield point.

**Parameters:**

- `channels` — Array of RxChannel handles to wait on
- `timeout_ms` — Optional timeout in milliseconds (Int) or as a string interval

**Returns:** Map with channel/value on success, or status on timeout/closed

**Examples:**

```ntnt
let [tx_a, rx_a] = channel()  // Wait for first value from either channel
let [tx_b, rx_b] = channel()
select([rx_a, rx_b])
select([rx_a, rx_b], 5000)  // Wait up to 5 seconds
```

**See also:** `channel`, `recv`, `recv_timeout`

*Since v0.4.6*

---

#### `send`

```ntnt
send(tx: TxChannel, value: Any) -> Bool
```

Sends a value through a channel using the sender handle (first element of channel()). Returns false if the receiver has been closed (crossbeam Disconnected). Serializable types: Int, Float, Bool, String, Array, Map, Struct, Enum.

**Parameters:**

- `tx` — The TxChannel sender handle (first element of channel())
- `value` — The value to send (must be serializable)

**Examples:**

```ntnt
send(tx, "hello")  // => true  // Send a string through the channel
```

**See also:** `channel`, `recv`, `recv_timeout`

*Since v0.4.6*

---

#### `sleep_ms`

```ntnt
sleep_ms(ms: Int) -> Unit
```

Pauses execution for the specified number of milliseconds. A task with a pending cancellation exits at a positive sleep_ms() call. Cancelling a sleeping task wakes it without waiting for the sleep to finish. Note: sleep() from std/time is NOT cancellation-aware — use this for spawned tasks.

**Parameters:**

- `ms` — Duration to sleep in milliseconds

**Examples:**

```ntnt
sleep_ms(1000)  // Sleep for 1 second (cancellation-aware)
```

*Since v0.4.6*

---

#### `spawn`

```ntnt
spawn(handler: Function) -> Task
```

Spawns a zero-parameter function as a background task. Returns a Task handle. The handler's closure environment is serialized for cross-thread use. Serializable capture types: Int, Float, Bool, String, Array, Map, Struct, Enum. The handler must have zero parameters (including no defaults).

**Parameters:**

- `handler` — A zero-parameter function to run in the background

**Returns:** Task handle for use with await_task, try_await, cancel_task

**Examples:**

```ntnt
spawn(fn() { 42 })  // Spawn a background task
```

**See also:** `await_task`, `try_await`, `cancel_task`

*Since v0.4.6*

---

#### `task_stats`

```ntnt
task_stats() -> Map
```

Returns six process-local, nonnegative Int accounting fields in constant time: active_tasks, tracked_tasks, retained_results, retained_result_bytes, history_records, history_bytes. No IDs, payloads, errors or captures. active_tasks counts slots reserved against NTNT_MAX_TASKS at registration, including delayed tasks, job workers and unfinished structured children. Completed tasks no longer occupy slots, even before the result is read. tracked_tasks includes running and completed heavy entries (also structured children), excluding compact history. retained_results counts unconsumed public outcomes, including failures/panics, not structured child results. Byte fields use existing estimated serialized/error and compact-history accounting, not process RSS, captures, channels or caller-owned results. Reads do not consume results, refresh inactivity, or trigger eviction; policy cleanup remains the existing reaper/completion/observation behavior.

**Returns:** Fixed six-key map of Int counts and estimated retained bytes

**Examples:**

```ntnt
len(task_stats())  // => 6  // Bounded accounting without task contents
```

**See also:** `try_await`, `await_task`

*Since v0.5.6*

---

#### `thread_count`

```ntnt
thread_count() -> Int
```

Returns the number of available CPU threads. Useful for sizing parallel work.

**Examples:**

```ntnt
thread_count()  // => 8  // Number of CPU threads
```

*Since v0.4.6*

---

#### `try_await`

```ntnt
try_await(task: Task) -> Map
```

Non-blocking peek; does not consume an available result. Enforces retention first, then refreshes available-result inactivity recency. Public results have a one-hour inactivity, 100000-result and 128 MiB estimated-storage budget. Consumed/expired records contain no payload and remain for at most 24 hours after retirement, 100000 records or 64 MiB estimated metadata. NTNT_TASK_REMOVAL_TTL overrides only history age. Pruned handles are unknown; this process-local history disappears on restart. Returns a map with "status" ("running", "completed", "failed", "panicked", "consumed", "expired") and "result" (Ok(value), Err(message), or None if still running/consumed/expired).

**Parameters:**

- `task` — The task handle

**Returns:** Map with status and result fields

**Examples:**

```ntnt
try_await(task)  // => {"status": "running", "result": None}  // Check task status
```

**See also:** `spawn`, `await_task`, `cancel_task`

*Since v0.4.6*

---

#### `try_recv`

```ntnt
try_recv(rx: RxChannel) -> Option<Any>
```

Non-blocking receive. Returns None if no value is available or all senders disconnected.

**Parameters:**

- `rx` — The RxChannel receiver handle (second element of channel())

**Examples:**

```ntnt
let [tx, rx] = channel()  // Check for a value without blocking
try_recv(rx)
```

**See also:** `recv`, `recv_timeout`

*Since v0.4.6*

---

## std/crypto

Cryptographic hashing and random value generation

```ntnt
import { base64_decode_bytes, base64url_encode_bytes, base64url_decode_bytes } from "std/crypto"
```

### Functions

| Function | Description |
|----------|-------------|
| [`aes_decrypt`](#aes_decrypt) | Decrypts AES-256-GCM encrypted data produced by aes_encrypt. The input is a Base64-encoded string containing the nonce and ciphertext. The key must be the same 64-character hex string used for encryption. |
| [`aes_encrypt`](#aes_encrypt) | Encrypts plaintext using AES-256-GCM authenticated encryption. The key must be a 64-character hex string (32 bytes). A random 96-bit nonce is generated for each call and prepended to the ciphertext before Base64 encoding. |
| [`aes_generate_key`](#aes_generate_key) | Generates a random 256-bit AES key, returned as a 64-character hex string. Use this key with aes_encrypt and aes_decrypt. |
| [`argon2_hash`](#argon2_hash) | Hashes a password using Argon2id, the recommended password hashing algorithm. Returns a PHC-format string that includes the salt and parameters. Uses OWASP-recommended defaults: m=19456 KiB, t=2 iterations, p=1 parallelism. |
| [`argon2_verify`](#argon2_verify) | Verifies a password against an Argon2 hash in PHC format. Returns true if the password matches, false otherwise (including for invalid hashes). |
| [`base64_decode`](#base64_decode) | Decodes a standard Base64-encoded string back to plaintext. Returns Err if the input is not valid Base64 or not valid UTF-8. |
| [`base64_decode_bytes`](#base64_decode_bytes) | Decode standard padded Base64 without interpreting UTF-8. Decoded payload is limited to 16 MiB. |
| [`base64_encode`](#base64_encode) | Encodes a string using standard Base64 encoding (RFC 4648). |
| [`base64_encode_bytes`](#base64_encode_bytes) | RFC4648 standard padded base64 of checked raw bytes. |
| [`base64url_decode`](#base64url_decode) | Decodes a URL-safe Base64-encoded string (no padding) back to plaintext. Returns Err if the input is not valid URL-safe Base64 or not valid UTF-8. |
| [`base64url_decode_bytes`](#base64url_decode_bytes) | Decode unpadded URL-safe Base64; decoded payload cap 16 MiB. |
| [`base64url_encode`](#base64url_encode) | Encodes a string using URL-safe Base64 encoding (no padding). Uses the URL_SAFE_NO_PAD alphabet, suitable for URLs and filenames. |
| [`base64url_encode_bytes`](#base64url_encode_bytes) | Encode checked raw bytes as URL-safe Base64 without padding. |
| [`csrf_generate`](#csrf_generate) | Generate a CSRF token and its HMAC signature for stateless CSRF protection. |
| [`csrf_validate`](#csrf_validate) | Validate a CSRF token against its HMAC hash. |
| [`hash_password`](#hash_password) | Hash a password using bcrypt with configurable cost factor. |
| [`hex_decode`](#hex_decode) | Decodes hex string to byte array. Returns Err for invalid hex. |
| [`hex_encode`](#hex_encode) | Encodes bytes or string as hex. |
| [`hmac_sha256`](#hmac_sha256) | HMAC-SHA256 lowercase hex over UTF-8 text or checked integer bytes in 0..255. |
| [`hmac_sha256_bytes`](#hmac_sha256_bytes) | HMAC-SHA256 as 32 raw bytes. Text uses UTF-8; arrays require integers in 0..255. |
| [`hmac_sha256_verify`](#hmac_sha256_verify) | Verify with RustCrypto MAC verification. Malformed hex or non-32-byte tags return Err; a valid mismatch returns Ok(false). |
| [`is_valid_hash`](#is_valid_hash) | Check if a string is a valid bcrypt hash format. |
| [`random_bytes`](#random_bytes) | Generates n cryptographically secure random bytes. Size limit 0-1048576. |
| [`random_hex`](#random_hex) | Generates n random bytes as hex string (2n chars). |
| [`sha256`](#sha256) | SHA-256 hash as hex string. Accepts text or checked integer bytes in 0..255. |
| [`sha256_bytes`](#sha256_bytes) | SHA-256 hash as byte array. Returns array of 32 integers (0-255). |
| [`sha256_file`](#sha256_file) | Compute the SHA-256 of a file by streaming its raw bytes through EOF. Keep the file unchanged while hashing. The caller can cancel and waits at most one hour, even if the OS blocks a read. Up to 32 concurrent readers are admitted. A stalled reader retains its slot until I/O returns. |
| [`sha384`](#sha384) | SHA-384 lowercase hex of exact UTF-8 or checked raw bytes. |
| [`sha384_bytes`](#sha384_bytes) | SHA-384 as 48 raw digest bytes for SRI. |
| [`sha512`](#sha512) | SHA-512 lowercase hex of UTF-8 text or checked integer bytes in 0..255. |
| [`sha512_bytes`](#sha512_bytes) | SHA-512 as 64 raw digest bytes; input bytes must be integers in 0..255. |
| [`utf8_decode`](#utf8_decode) | Decode checked bytes as UTF-8; invalid UTF-8 returns Err without lossy replacement. |
| [`utf8_encode`](#utf8_encode) | Encode text as exact UTF-8 bytes. |
| [`uuid`](#uuid) | Generates a random UUID v4 string. |
| [`verify_password`](#verify_password) | Verify a password against a bcrypt hash. |

#### `aes_decrypt`

```ntnt
aes_decrypt(ciphertext: String, key: String) -> Result<String, String>
```

Decrypts AES-256-GCM encrypted data produced by aes_encrypt. The input is a Base64-encoded string containing the nonce and ciphertext. The key must be the same 64-character hex string used for encryption.

**Parameters:**

- `ciphertext` — The Base64-encoded string from aes_encrypt
- `key` — A 64-character hex string (256-bit key)

**Returns:** Ok(plaintext) on success, Err(message) on failure (wrong key, tampered data, etc.)

**Examples:**

```ntnt
aes_decrypt(encrypted, key)  // Returns Ok with original plaintext
```

**See also:** `aes_encrypt`, `aes_generate_key`

*Since v0.3.13*

---

#### `aes_encrypt`

```ntnt
aes_encrypt(plaintext: String, key: String) -> Result<String, String>
```

Encrypts plaintext using AES-256-GCM authenticated encryption. The key must be a 64-character hex string (32 bytes). A random 96-bit nonce is generated for each call and prepended to the ciphertext before Base64 encoding.

**Parameters:**

- `plaintext` — The string to encrypt
- `key` — A 64-character hex string (256-bit key from aes_generate_key)

**Returns:** Ok(base64_encoded_nonce_and_ciphertext) on success, Err(message) on failure

**Examples:**

```ntnt
aes_encrypt("secret data", aes_generate_key())  // Returns Ok with base64 ciphertext
```

**See also:** `aes_decrypt`, `aes_generate_key`

*Since v0.3.13*

---

#### `aes_generate_key`

```ntnt
aes_generate_key() -> String
```

Generates a random 256-bit AES key, returned as a 64-character hex string. Use this key with aes_encrypt and aes_decrypt.

**Returns:** 64-character hex string representing a 256-bit key

**Examples:**

```ntnt
aes_generate_key()  // Returns a 64-char hex string like 'a1b2c3d4...'
```

**See also:** `aes_encrypt`, `aes_decrypt`

*Since v0.3.13*

---

#### `argon2_hash`

```ntnt
argon2_hash(password: String) -> String
```

Hashes a password using Argon2id, the recommended password hashing algorithm. Returns a PHC-format string that includes the salt and parameters. Uses OWASP-recommended defaults: m=19456 KiB, t=2 iterations, p=1 parallelism.

**Parameters:**

- `password` — The plaintext password to hash

**Returns:** PHC-format hash string starting with $argon2id$

**Examples:**

```ntnt
argon2_hash("my_password")  // Returns '$argon2id$v=19$m=19456,t=2,p=1$...'
```

**See also:** `argon2_verify`, `hash_password`

*Since v0.3.13*

---

#### `argon2_verify`

```ntnt
argon2_verify(password: String, hash: String) -> Bool
```

Verifies a password against an Argon2 hash in PHC format. Returns true if the password matches, false otherwise (including for invalid hashes).

**Parameters:**

- `password` — The plaintext password to verify
- `hash` — The Argon2 PHC-format hash string to verify against

**Returns:** true if password matches, false otherwise

**Examples:**

```ntnt
argon2_verify("my_password", argon2_hash("my_password"))  // => true  // Correct password
argon2_verify("wrong", argon2_hash("my_password"))  // => false  // Wrong password
```

**See also:** `argon2_hash`, `verify_password`

*Since v0.3.13*

---

#### `base64_decode`

```ntnt
base64_decode(encoded: String) -> Result<String, String>
```

Decodes a standard Base64-encoded string back to plaintext. Returns Err if the input is not valid Base64 or not valid UTF-8.

**Parameters:**

- `encoded` — The Base64-encoded string to decode

**Returns:** Ok(decoded_string) on success, Err(message) on failure

**Examples:**

```ntnt
base64_decode("SGVsbG8sIFdvcmxkIQ==")  // => Ok("Hello, World!")  // Decode base64 string
base64_decode("!!!invalid!!!")  // => Err("...")  // Invalid base64 returns Err
```

**See also:** `base64_encode`, `base64url_decode`

*Since v0.3.13*

---

#### `base64_decode_bytes`

```ntnt
base64_decode_bytes(encoded: String) -> Result<Array<Int>, String>
```

Decode standard padded Base64 without interpreting UTF-8. Decoded payload is limited to 16 MiB.

**Parameters:**

- `encoded` — Standard Base64 text.

**Examples:**

```ntnt
base64_decode_bytes("AP8=")  // => Ok([0, 255])  // Decode binary bytes
```

*Since v0.5.4*

---

#### `base64_encode`

```ntnt
base64_encode(data: String) -> String
```

Encodes a string using standard Base64 encoding (RFC 4648).

**Parameters:**

- `data` — The string to encode

**Returns:** Base64-encoded string

**Examples:**

```ntnt
base64_encode("Hello, World!")  // => "SGVsbG8sIFdvcmxkIQ=="  // Standard base64 encoding
```

**See also:** `base64_decode`, `base64url_encode`

*Since v0.3.13*

---

#### `base64_encode_bytes`

```ntnt
base64_encode_bytes(data: Array<Int>) -> String
```

RFC4648 standard padded base64 of checked raw bytes.

Rejects non-integers and bytes outside 0..255 with a type error.

**Parameters:**

- `data` — Array of integer bytes in 0..255; strings are not accepted.

**Examples:**

```ntnt
base64_encode_bytes([97, 98, 99])  // Encode exact bytes
```

*Since v0.5.4*

---

#### `base64url_decode`

```ntnt
base64url_decode(encoded: String) -> Result<String, String>
```

Decodes a URL-safe Base64-encoded string (no padding) back to plaintext. Returns Err if the input is not valid URL-safe Base64 or not valid UTF-8.

**Parameters:**

- `encoded` — The URL-safe Base64-encoded string to decode

**Returns:** Ok(decoded_string) on success, Err(message) on failure

**Examples:**

```ntnt
base64url_decode("SGVsbG8sIFdvcmxkIQ")  // => Ok("Hello, World!")  // Decode URL-safe base64
base64url_decode("!!!")  // => Err("...")  // Invalid input returns Err
```

**See also:** `base64url_encode`, `base64_decode`

*Since v0.3.13*

---

#### `base64url_decode_bytes`

```ntnt
base64url_decode_bytes(encoded: String) -> Result<Array<Int>, String>
```

Decode unpadded URL-safe Base64; decoded payload cap 16 MiB.

**Parameters:**

- `encoded` — URL-safe unpadded Base64 text.

**Examples:**

```ntnt
base64url_decode_bytes("_w")  // Convert exact bytes
```

*Since v0.5.4*

---

#### `base64url_encode`

```ntnt
base64url_encode(data: String) -> String
```

Encodes a string using URL-safe Base64 encoding (no padding). Uses the URL_SAFE_NO_PAD alphabet, suitable for URLs and filenames.

**Parameters:**

- `data` — The string to encode

**Returns:** URL-safe Base64-encoded string without padding

**Examples:**

```ntnt
base64url_encode("Hello, World!")  // => "SGVsbG8sIFdvcmxkIQ"  // URL-safe base64 (no padding)
```

**See also:** `base64url_decode`, `base64_encode`

*Since v0.3.13*

---

#### `base64url_encode_bytes`

```ntnt
base64url_encode_bytes(data: Array<Int>) -> String
```

Encode checked raw bytes as URL-safe Base64 without padding.

**Parameters:**

- `data` — Checked integer bytes in 0..255.

**Examples:**

```ntnt
base64url_encode_bytes([255])  // Convert exact bytes
```

*Since v0.5.4*

---

#### `csrf_generate`

```ntnt
csrf_generate(session?: String) -> Map<String, String>
```

Generate a CSRF token and its HMAC signature for stateless CSRF protection.

Returns a map with `token` (random value) and `hash` (HMAC-SHA256 signature). Embed both in hidden form fields and validate them on POST with `csrf_validate`.

Pass something only this visitor has, such as a session ID, to tie the token to them. Without it, a token works for any visitor and until the server restarts. Apps that use `std/auth` should use `csrf_field(req)`.

**Parameters:**

- `session` — A value that identifies this visitor's session. It must not be empty.

**Returns:** A map with keys `"token"` and `"hash"`.

**Examples:**

```ntnt
csrf_generate(session_id)  // Returns map { \"token\": \"...\", \"hash\": \"...\" }
```

**Errors:**

- **RuntimeError**: csrf_generate() session must not be empty — *Fix: Pass this visitor's session ID*

**See also:** `csrf_validate`, `hmac_sha256`, `uuid`

*Since v0.3.0*

---

#### `csrf_validate`

```ntnt
csrf_validate(token: String, hash: String, session?: String, max_age?: Int) -> Bool
```

Validate a CSRF token against its HMAC hash.

Pass the same `session` that `csrf_generate` was given. The token is then valid only for that session, and for `max_age` seconds. A token made without a session is never valid for one, and the reverse.

Tokens are signed with a secret this process makes when it starts, so they stop working after a restart and on other servers.

**Parameters:**

- `token` — The CSRF token from the form submission.
- `hash` — The HMAC hash from the form submission.
- `session` — The value given to `csrf_generate`.
- `max_age` — How many seconds a session's token lasts (default: 86400, one day).

**Returns:** `true` if the token is valid, `false` otherwise.

**Examples:**

```ntnt
csrf_validate("some-token", "some-hash", session_id)  // => false  // Invalid token returns false
```

**Errors:**

- **RuntimeError**: csrf_validate() session must not be empty — *Fix: Refuse the request when the visitor has no session*

**See also:** `csrf_generate`, `hmac_sha256`

*Since v0.3.0*

---

#### `hash_password`

```ntnt
hash_password(password: String, cost?: Int) -> Result<String, String>
```

Hash a password using bcrypt with configurable cost factor.

Returns a bcrypt hash string that can be stored in the database. The hash includes the salt, so no separate salt storage is needed. The default cost of 12 provides good security for most applications. Higher costs are more secure but slower — each increment doubles the time.

**Parameters:**

- `password` — The plaintext password to hash
- `cost` — Work factor (10-31). Default 12. Higher = slower but more secure.

**Returns:** Ok(hash_string) on success, Err(message) on failure

**Examples:**

```ntnt
hash_password("secret123")  // => Ok("$2b$12$...")  // Hash with default cost
hash_password("secret123", 10)  // => Ok("$2b$10$...")  // Hash with minimum cost (faster but still secure)
hash_password("secret123", 14)  // => Ok("$2b$14$...")  // Hash with higher cost (more secure)
```

**Errors:**

- **InvalidCost**: Cost must be between 10 and 31 — *Fix: Use a cost value of 10 or higher (OWASP minimum)*

**See also:** `verify_password`, `is_valid_hash`

*Since v0.4.0*

---

#### `hex_decode`

```ntnt
hex_decode(hex: String) -> Result<Array<Int>, String>
```

Decodes hex string to byte array. Returns Err for invalid hex.

**Parameters:**

- `hex` — The hex string to decode

**Examples:**

```ntnt
hex_decode("6869")  // => Ok([104, 105])  // Decode hex to bytes for 'hi'
hex_decode("zz")  // => Err("...")  // Invalid hex returns Err
```

**See also:** `hex_encode`

*Since v0.2.0*

---

#### `hex_encode`

```ntnt
hex_encode(data: Array<Int> | String) -> String
```

Encodes bytes or string as hex.

**Parameters:**

- `data` — Byte array or string to encode

**Examples:**

```ntnt
hex_encode("hi")  // => "6869"
```

**See also:** `hex_decode`

*Since v0.2.0*

---

#### `hmac_sha256`

```ntnt
hmac_sha256(key: String | Array<Int>, data: String | Array<Int>) -> String
```

HMAC-SHA256 lowercase hex over UTF-8 text or checked integer bytes in 0..255.

**Parameters:**

- `key` — The secret key for HMAC
- `data` — The data to authenticate

**Examples:**

```ntnt
hmac_sha256("secret", "message")  // Returns HMAC-SHA256 as 64-char hex string
```

**See also:** `sha256`

*Since v0.2.0*

---

#### `hmac_sha256_bytes`

```ntnt
hmac_sha256_bytes(key: String | Array<Int>, data: String | Array<Int>) -> Array<Int>
```

HMAC-SHA256 as 32 raw bytes. Text uses UTF-8; arrays require integers in 0..255.

**Parameters:**

- `key` — UTF-8 text or checked raw key bytes.
- `data` — UTF-8 text or checked raw message bytes.

**Examples:**

```ntnt
hmac_sha256_bytes([1, 2], [0, 255])  // Authenticate binary data
```

*Since v0.5.4*

---

#### `hmac_sha256_verify`

```ntnt
hmac_sha256_verify(key: String | Array<Int>, data: String | Array<Int>, expected: String | Array<Int>) -> Result<Bool, String>
```

Verify with RustCrypto MAC verification. Malformed hex or non-32-byte tags return Err; a valid mismatch returns Ok(false).

**Parameters:**

- `key` — UTF-8 text or checked raw key bytes.
- `data` — UTF-8 text or checked raw message bytes.
- `expected` — Exactly 32 checked bytes or 64 hexadecimal digits.

**Examples:**

```ntnt
hmac_sha256_verify("key", "message", hmac_sha256("key", "message"))  // => Ok(true)  // Verify an authentic tag
```

*Since v0.5.4*

---

#### `is_valid_hash`

```ntnt
is_valid_hash(hash: String) -> Bool
```

Check if a string is a valid bcrypt hash format.

This is useful for migrations or validating data before calling verify_password. Does NOT verify the hash is correct — only that it has valid bcrypt structure.

**Parameters:**

- `hash` — The string to check

**Returns:** true if the string matches bcrypt hash format, false otherwise

**Examples:**

```ntnt
is_valid_hash("$2b$12$LQv3c1yqBWVHxkd0LHAkCOYz6TtxMQJqhN8/X4.V")  // => true  // Valid bcrypt hash
is_valid_hash("not-a-hash")  // => false  // Plain string
is_valid_hash("")  // => false  // Empty string
is_valid_hash("$2a$10$N9qo8uLOickgx2ZMRZoMye")  // => false  // Truncated hash
```

**See also:** `hash_password`, `verify_password`

*Since v0.4.0*

---

#### `random_bytes`

```ntnt
random_bytes(n: Int) -> Array<Int>
```

Generates n cryptographically secure random bytes. Size limit 0-1048576.

**Parameters:**

- `n` — Number of random bytes to generate

**Examples:**

```ntnt
random_bytes(16)  // Returns 16 random bytes as array of integers 0-255
```

**Errors:**

- **RuntimeError**: size must be 0-1048576 — *Fix: Reduce the requested byte count*

*Since v0.2.0*

---

#### `random_hex`

```ntnt
random_hex(n: Int) -> String
```

Generates n random bytes as hex string (2n chars).

**Parameters:**

- `n` — Number of random bytes to generate

**Examples:**

```ntnt
random_hex(8)  // Returns 16-char hex string from 8 random bytes
```

**See also:** `random_bytes`

*Since v0.2.0*

---

#### `sha256`

```ntnt
sha256(data: String | Array<Int>) -> String
```

SHA-256 hash as hex string. Accepts text or checked integer bytes in 0..255.

**Parameters:**

- `data` — The input data to hash (string or byte array)

**Examples:**

```ntnt
sha256("hello")  // => "2cf24dba..."  // Hash a string
```

*Since v0.2.0*

---

#### `sha256_bytes`

```ntnt
sha256_bytes(data: String | Array<Int>) -> Array<Int>
```

SHA-256 hash as byte array. Returns array of 32 integers (0-255).

**Parameters:**

- `data` — UTF-8 text or checked integer bytes in 0..255.

**Examples:**

```ntnt
sha256_bytes("hello")[0]  // => 44  // First byte of SHA-256 hash of 'hello'
```

**See also:** `sha256`

*Since v0.2.0*

---

#### `sha256_file`

```ntnt
sha256_file(path: String) -> Result<String, String>
```

Compute the SHA-256 of a file by streaming its raw bytes through EOF. Keep the file unchanged while hashing. The caller can cancel and waits at most one hour, even if the OS blocks a read. Up to 32 concurrent readers are admitted. A stalled reader retains its slot until I/O returns.

**Parameters:**

- `path` — Path to a regular file.

**Returns:** Ok with the 64 lowercase hex digits, or Err on I/O failure, cancellation, timeout or saturation.

**Examples:**

```ntnt
sha256_file("empty.bin")  // => Ok("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")  // Hash an empty file
let digest = sha256_file("archive.zip")?  // Propagate a missing or unreadable file error
```

**Errors:**

- **TypeError**: sha256_file() requires a string path — *Fix: Pass a String path to a regular file*

**See also:** `sha256`, `sha256_bytes`

*Since v0.6.8*

---

#### `sha384`

```ntnt
sha384(data: String | Array<Int>) -> String
```

SHA-384 lowercase hex of exact UTF-8 or checked raw bytes.

Rejects non-integers and bytes outside 0..255 with a type error.

**Parameters:**

- `data` — Exact input bytes; strings use UTF-8.

**Examples:**

```ntnt
sha384([97, 98, 99])  // Encode exact bytes
```

*Since v0.5.4*

---

#### `sha384_bytes`

```ntnt
sha384_bytes(data: String | Array<Int>) -> Array<Int>
```

SHA-384 as 48 raw digest bytes for SRI.

Rejects non-integers and bytes outside 0..255 with a type error.

**Parameters:**

- `data` — Exact input bytes; strings use UTF-8.

**Examples:**

```ntnt
sha384_bytes([97, 98, 99])  // Encode exact bytes
```

*Since v0.5.4*

---

#### `sha512`

```ntnt
sha512(data: String | Array<Int>) -> String
```

SHA-512 lowercase hex of UTF-8 text or checked integer bytes in 0..255.

**Parameters:**

- `data` — UTF-8 text or checked integer bytes in 0..255.

**Examples:**

```ntnt
sha512("abc")  // Compute a 128-character lowercase digest
```

*Since v0.5.4*

---

#### `sha512_bytes`

```ntnt
sha512_bytes(data: String | Array<Int>) -> Array<Int>
```

SHA-512 as 64 raw digest bytes; input bytes must be integers in 0..255.

**Parameters:**

- `data` — UTF-8 text or checked integer bytes in 0..255.

**Examples:**

```ntnt
sha512_bytes([0, 255])  // Compute 64 raw digest bytes
```

*Since v0.5.4*

---

#### `utf8_decode`

```ntnt
utf8_decode(data: Array<Int>) -> Result<String, String>
```

Decode checked bytes as UTF-8; invalid UTF-8 returns Err without lossy replacement.

**Parameters:**

- `data` — Checked integer bytes in 0..255; invalid UTF-8 returns Err.

**Examples:**

```ntnt
utf8_decode([104, 105])  // Convert exact bytes
```

*Since v0.5.4*

---

#### `utf8_encode`

```ntnt
utf8_encode(text: String) -> Array<Int>
```

Encode text as exact UTF-8 bytes.

**Parameters:**

- `text` — Text to encode without normalization.

**Examples:**

```ntnt
utf8_encode("hello")  // Convert exact bytes
```

*Since v0.5.4*

---

#### `uuid`

```ntnt
uuid() -> String
```

Generates a random UUID v4 string.

**Examples:**

```ntnt
uuid()  // => "550e8400-e29b-41d4-a716-446655440000"  // Random UUID v4
```

*Since v0.2.0*

---

#### `verify_password`

```ntnt
verify_password(password: String, hash: String) -> Result<Bool, String>
```

Verify a password against a bcrypt hash.

Returns Ok(true) if the password matches, Ok(false) if it doesn't match, or Err if the hash is malformed.

**Parameters:**

- `password` — The plaintext password to verify
- `hash` — The bcrypt hash to verify against

**Returns:** Ok(true) if match, Ok(false) if no match, Err(message) if hash is invalid

**Examples:**

```ntnt
verify_password("secret123", "$2b$12$...valid_hash...")  // => Ok(true)  // Correct password
verify_password("wrong", "$2b$12$...valid_hash...")  // => Ok(false)  // Wrong password
verify_password("secret", "not-a-hash")  // => Err("...")  // Invalid hash format
```

**See also:** `hash_password`, `is_valid_hash`

*Since v0.4.0*

---

## std/csv

CSV parsing and generation

```ntnt
import { parse_csv, parse_with_headers, stringify } from "std/csv"
```

### Functions

| Function | Description |
|----------|-------------|
| [`parse_csv`](#parse_csv) | Parses a CSV string into an array of rows, where each row is an array of strings. |
| [`parse_with_headers`](#parse_with_headers) | Parses CSV into an array of maps using the first row as column headers. |
| [`stringify`](#stringify) | Converts an array of rows to a CSV string. |
| [`stringify_with_headers`](#stringify_with_headers) | Converts an array of maps to a CSV string with a header row. |

#### `parse_csv`

```ntnt
parse_csv(csv: String) -> Array<Array<String>>
```

Parses a CSV string into an array of rows, where each row is an array of strings.

Keeps whitespace, commas, line breaks and escaped double-quotes inside quotes. Trims unquoted fields. Skips blank lines but keeps a line of "" as one empty field.

**Parameters:**

- `csv` — The CSV string to parse

**Returns:** Array of rows, each row an array of field strings

**Examples:**

```ntnt
parse_csv("a,b\n1,2")  // => [["a", "b"], ["1", "2"]]  // Basic CSV parsing
```

**Errors:**

- **TypeError**: parse_csv() requires a string — *Fix: Pass a CSV string*

**See also:** `parse_with_headers`, `stringify`

*Since v0.2.0*

---

#### `parse_with_headers`

```ntnt
parse_with_headers(csv: String) -> Array<Map<String, String>>
```

Parses CSV into an array of maps using the first row as column headers.

The first row defines the map keys. Each subsequent row becomes a map with those keys mapped to the corresponding field values. Quoted headers and values keep their whitespace; unquoted ones are trimmed.

**Parameters:**

- `csv` — The CSV string with a header row

**Returns:** Array of maps, one per data row

**Examples:**

```ntnt
parse_with_headers("name,age\nAlice,30")  // => [map { "name": "Alice", "age": "30" }]  // Headers become map keys
```

**Errors:**

- **TypeError**: csv.parse_with_headers() requires a string — *Fix: Pass a CSV string*

**See also:** `parse_csv`, `stringify_with_headers`

*Since v0.2.0*

---

#### `stringify`

```ntnt
stringify(rows: Array<Array<Any>>) -> String
```

Converts an array of rows to a CSV string.

Quotes fields with leading or trailing whitespace, commas, quotes or line breaks. Embedded double-quotes are doubled. Some(x) and Ok(x) are written as x, None leaves the field empty, and an Err, a function or a TCP socket is refused. Do not export handles: map fields can appear in the file. A row with one empty field is written as "".

**Parameters:**

- `rows` — Array of arrays, each inner array is a row

**Returns:** CSV-formatted string

**Examples:**

```ntnt
stringify([["a", "b"], [1, 2]])  // => "a,b\n1,2"  // Array rows to CSV
```

**Errors:**

- **TypeError**: csv.stringify() requires an array — *Fix: Pass an array of row arrays*

**See also:** `stringify_with_headers`, `parse_csv`

*Since v0.2.0*

---

#### `stringify_with_headers`

```ntnt
stringify_with_headers(rows: Array<Map>, headers: Array<String>) -> String
```

Converts an array of maps to a CSV string with a header row.

The headers array defines both the column order and the header row. Each map row is serialized by looking up the header keys. Values are written as `stringify` writes them. The same quoting rules apply to headers.

**Parameters:**

- `rows` — Array of maps, one per data row
- `headers` — Array of column names (also used as map keys)

**Returns:** CSV string with header row followed by data rows

**Examples:**

```ntnt
stringify_with_headers([map { "name": "Alice" }], ["name"])  // => "name\nAlice"  // Maps to CSV with headers
```

**Errors:**

- **TypeError**: csv.stringify_with_headers() first arg must be array — *Fix: Pass array of maps*

**See also:** `stringify`, `parse_with_headers`

*Since v0.2.0*

---

## std/db/postgres

PostgreSQL database operations

```ntnt
import { connect, query, query_one } from "std/db/postgres"
```

### Functions

| Function | Description |
|----------|-------------|
| [`begin`](#begin) | Begin a database transaction. |
| [`close`](#close) | Close a PostgreSQL database connection handle. |
| [`commit`](#commit) | Commit the current transaction. |
| [`connect`](#connect) | Open or reuse a shared connection pool to a PostgreSQL database. |
| [`execute`](#execute) | Execute a SQL statement and return the number of affected rows. |
| [`query`](#query) | Execute a SQL query and return all matching rows. |
| [`query_one`](#query_one) | Execute a SQL query and return at most one row. |
| [`rollback`](#rollback) | Roll back the current transaction. |

#### `begin`

```ntnt
begin(conn: Connection) -> Result<Connection, String>
```

Begin a database transaction.

Checks out a dedicated connection from the pool and issues a SQL BEGIN statement. On success the same connection handle is returned inside Result::Ok -- subsequent query() and execute() calls on that handle operate within the transaction until commit() or rollback() is called. If a request, task, job or WebSocket callback opens a transaction and ends without finishing it, it is rolled back.

**Parameters:**

- `conn` — A Connection handle obtained from connect()

**Returns:** Result::Ok containing the Connection handle (now in a transaction), or Result::Err with a description

**Examples:**

```ntnt
begin(db)  // => Result::Ok(Connection)  // Start a transaction
```

**Errors:**

- **RuntimeError**: Failed to lock connection: ... — *Fix: Ensure the connection is not being used concurrently*

**See also:** `commit`, `rollback`, `execute`, `query`

*Since v0.2.0*

---

#### `close`

```ntnt
close(conn: Connection) -> Bool
```

Close a PostgreSQL database connection handle.

Invalidates this logical handle and rolls back its open transaction. The shared pool stays cached for reuse, but is eligible for LRU eviction when no handle or in-flight operation or transaction snapshot retains it. Returns true if the handle was accepted for close, false otherwise.

**Parameters:**

- `conn` — A Connection handle obtained from connect()

**Returns:** true if the connection was successfully closed, false if it was not found

**Examples:**

```ntnt
close(db)  // => true  // Close an open connection
```

**Errors:**

- **TypeError**: Expected a database connection handle — *Fix: Pass a Connection handle returned by connect()*

**See also:** `connect`

*Since v0.2.0*

---

#### `commit`

```ntnt
commit(conn: Connection) -> Result<Bool, String>
```

Commit the current transaction.

Issues a SQL COMMIT on the dedicated transaction connection, making all changes since the last begin() permanent. Returns true on success. The dedicated connection is returned to the pool after commit.

**Parameters:**

- `conn` — A Connection handle with an active transaction from begin()

**Returns:** true on success, or Result::Err with a description on failure

**Examples:**

```ntnt
commit(db)  // => true  // Commit an active transaction
```

**Errors:**

- **RuntimeError**: COMMIT failed: ... — *Fix: Ensure a transaction was started with begin() before committing*

**See also:** `begin`, `rollback`

*Since v0.2.0*

---

#### `connect`

```ntnt
connect(connection_string: String) -> Result<Connection, String>
```

Open or reuse a shared connection pool to a PostgreSQL database.

Establishes a URL-keyed shared connection pool using the provided connection string and returns an opaque connection handle that can be passed to query, execute, and transaction functions. Repeated connect() calls with the same connection string reuse the verified shared pool, so request-path connect() calls use the fast path instead of creating a new pool each time. close(handle) invalidates the logical handle and rolls back its open transaction. Unused shared pools stay cached until LRU eviction is needed to admit a different connection key. Each process permits at most 32 shared pools, including pending creations. NTNT_POSTGRES_MAX_SHARED_POOLS overrides this with a positive integer and is read once at first connect; zero is invalid, not an unlimited mode. Invalid configuration or a full registry with no unused pool returns Err. Same-key concurrent connects share one verification. Active handles, in-flight operations and transaction snapshots prevent pool eviction. Pool size defaults to 5 connections per pool (configurable via NTNT_DB_POOL_SIZE env var). Note: each worker has its own process-local shared pools, so total connections = num_workers × num_databases × pool_size.

TLS follows sslmode: verify-full checks the certificate chain and host name (host CA store, or sslrootcert=/absolute/ca.pem), verify-ca the chain only (sslrootcert required), require encrypts without verifying the server, disable is plaintext. prefer and allow are rejected because they can fall back to plaintext. Without sslmode, a connection is plaintext only when every host is local (127.0.0.1, ::1, localhost, a Unix socket, or a single-label name such as a Docker service "db"); otherwise it uses verify-full. sslrootcert without sslmode means verify-full, local hosts included. TLS never falls back to plaintext, and the pool identity includes the TLS policy. Trust is read when a pool is created; restart after changing it. With hostaddr and no host, the address is the TLS identity: verify-full then needs a certificate for that IP address. Each new physical connection gets connect_timeout (10 seconds by default) per address for socket setup, TLS negotiation, startup and session checks. Host lookup counts against the first address. A stalled attempt is closed; later addresses and hosts get fresh budgets. This does not limit waiting for a free pool slot or running a query.

**Parameters:**

- `connection_string` — A PostgreSQL connection URI (e.g. "postgres://user:pass@localhost/mydb")

**Returns:** Result::Ok containing a Connection map handle, or Result::Err with a description

**Examples:**

```ntnt
connect("postgres://user:pass@localhost/mydb")  // => Result::Ok(Connection)  // Open a database connection
connect("postgres://app:secret@db.example.com/app?sslmode=verify-full&sslrootcert=/etc/ssl/db-ca.pem")  // => Result::Ok(Connection)  // Verified TLS with a private CA
```

**Errors:**

- **TypeError**: connect() requires a connection string — *Fix: Pass a String connection URI as the argument*

**Gotchas:**

- Without sslmode, a host name with a dot (db.example.com) gets verify-full against the host CA store; add sslmode=disable only for a trusted private network

**See also:** `close`, `query`, `execute`, `begin`

*Since v0.2.0*

---

#### `execute`

```ntnt
execute(conn: Connection, sql: String, params: Array | Unit) -> Result<Int, String>
```

Execute a SQL statement and return the number of affected rows.

Use this for INSERT, UPDATE, DELETE, and other statements that do not return row data. Parameters use $1, $2, ... placeholders. The Ok variant contains an Int representing the count of rows affected. Uses the same temporal String parameter coercion as query().

**Parameters:**

- `conn` — A Connection handle obtained from connect()
- `sql` — The SQL statement string with optional $N parameter placeholders
- `params` — Array of scalars or one-dimensional lists. Some and Ok bind the enclosed value. None and unit bind NULL. Pass unit or [] for no parameters.

**Returns:** Result::Ok containing the Int count of affected rows, or Result::Err with a description

**Examples:**

```ntnt
execute(db, "INSERT INTO users (name) VALUES ($1)", ["Alice"])  // => Result::Ok(1)  // Insert one row
```

**Errors:**

- **TypeError**: execute() requires (connection, sql_string, params_array) — *Fix: Provide (Connection, String, Array) arguments*

**See also:** `query`, `query_one`, `connect`, `begin`

*Since v0.2.0*

---

#### `query`

```ntnt
query(conn: Connection, sql: String, params: Array | Unit) -> Result<Array<Map>, String>
```

Execute a SQL query and return all matching rows.

Runs a parameterized SELECT (or any row-returning statement) against the database. Parameters use PostgreSQL $1, $2, ... placeholders. Each returned row is a Map whose keys are column names. Pass an empty array or Unit when no parameters are needed. Strings bind directly to DATE (YYYY-MM-DD), TIME (HH:MM:SS[.fraction]), TIMESTAMP (date + T/space + time, no timezone), and TIMESTAMPTZ (RFC 3339 with Z or a numeric offset). Fractions truncate to microseconds. Invalid temporal strings, including leap seconds, return Err without echoing input. Numbers and Bools are sent as the type the query asks for, and Some(x) and Ok(x) as x. A value that doesn't fit, or an Err, returns Err.

**Parameters:**

- `conn` — A Connection handle obtained from connect()
- `sql` — The SQL query string with optional $N parameter placeholders
- `params` — Array of scalars or one-dimensional lists. Some and Ok bind the enclosed value. None and unit bind NULL. Pass unit or [] for no parameters.

**Returns:** Result::Ok containing an Array of row Maps, or Result::Err with a description

**Examples:**

```ntnt
query(db, "SELECT * FROM users WHERE active = $1", [true])  // => Result::Ok([...])  // Query with parameters
```

**Errors:**

- **TypeError**: query() requires (connection, sql_string, params_array) — *Fix: Provide (Connection, String, Array) arguments*

**Gotchas:**

- SQL NULL column values are returned as None, not Unit
- An unreadable column returns Err naming the column and type, not partial results. The statement already ran; do not blindly retry writes.

**See also:** `query_one`, `execute`, `connect`

*Since v0.2.0*

---

#### `query_one`

```ntnt
query_one(conn: Connection, sql: String, params: Array | Unit) -> Result<Map | None, String>
```

Execute a SQL query and return at most one row.

Behaves like query() but uses PostgreSQL's query_opt internally to return either a single row Map or None when no row matches. Ideal for lookups by primary key or unique column. Uses the same temporal String parameter coercion as query().

**Parameters:**

- `conn` — A Connection handle obtained from connect()
- `sql` — The SQL query string with optional $N parameter placeholders
- `params` — Array of scalars or one-dimensional lists. Some and Ok bind the enclosed value. None and unit bind NULL. Pass unit or [] for no parameters.

**Returns:** Result::Ok containing a row Map or None if no match, or Result::Err with a description

**Examples:**

```ntnt
query_one(db, "SELECT * FROM users WHERE id = $1", [1])  // => Result::Ok({...})  // Fetch one row by ID
query_one(db, "SELECT * FROM users WHERE id = $1", [999])  // => Result::Ok(None)  // No matching row
```

**Errors:**

- **TypeError**: query_one() requires (connection, sql_string, params_array) — *Fix: Provide (Connection, String, Array) arguments*

**Gotchas:**

- SQL NULL column values are returned as None, not Unit
- An unreadable column returns Err naming the column and type, not partial results. The statement already ran; do not blindly retry writes.
- After `otherwise`, the value is a Map (row found) or None (no match). Use `is_none(user)` or `user == None` to check for no match — both work.

**See also:** `query`, `execute`, `connect`

*Since v0.2.0*

---

#### `rollback`

```ntnt
rollback(conn: Connection) -> Result<Bool, String>
```

Roll back the current transaction.

Issues a SQL ROLLBACK on the dedicated transaction connection, discarding all changes made since the last begin(). Returns true on success. The dedicated connection is returned to the pool after rollback.

**Parameters:**

- `conn` — A Connection handle with an active transaction from begin()

**Returns:** true on success, or Result::Err with a description on failure

**Examples:**

```ntnt
rollback(db)  // => true  // Roll back an active transaction
```

**Errors:**

- **RuntimeError**: ROLLBACK failed: ... — *Fix: Ensure a transaction was started with begin() before rolling back*

**See also:** `begin`, `commit`

*Since v0.2.0*

---

## std/db/sqlite

SQLite database operations

```ntnt
import { connect, query, query_one } from "std/db/sqlite"
```

### Functions

| Function | Description |
|----------|-------------|
| [`begin`](#begin) | Begin a database transaction. |
| [`close`](#close) | Close a SQLite database connection. |
| [`commit`](#commit) | Commit the current transaction. |
| [`connect`](#connect) | Open a connection to a SQLite database. |
| [`execute`](#execute) | Execute a SQL statement and return the number of affected rows. |
| [`query`](#query) | Execute a SELECT query and return all matching rows. |
| [`query_one`](#query_one) | Execute a SELECT query and return a single row. |
| [`rollback`](#rollback) | Roll back the current transaction. |

#### `begin`

```ntnt
begin(conn: Connection, options?: Map) -> Result<Connection, String>
```

Begin a database transaction.

Starts a new SQLite transaction on the given connection. All subsequent execute and query calls on this connection will be part of the transaction until commit() or rollback() is called. Returns the same connection handle wrapped in a Result for chaining. If a request, task, job or WebSocket callback opens a transaction and ends without finishing it, it is rolled back. Omitting options or passing map {} starts a deferred transaction, as does mode: "deferred". Use mode: "immediate" to reserve the writer at BEGIN, before any read-modify-write work; competing writers may return Result::Err after the connection's busy timeout. Mode "exclusive" also blocks readers outside WAL mode; in WAL mode it has the same locking behavior as immediate. Modes are exact lowercase strings. Invalid options return Result::Err without starting a transaction. Nested transactions remain unsupported.

**Parameters:**

- `conn` — A connection handle obtained from connect()
- `options` — Optional map with mode: "deferred", "immediate", or "exclusive"; no other keys are accepted

**Returns:** Result containing the connection handle on success, or an error string on failure

**Examples:**

```ntnt
begin(db)  // => Result::Ok(db)  // Start a transaction
begin(db, map { mode: "immediate" })  // => Result::Ok(db)  // Reserve the writer before read-modify-write work
```

**Errors:**

- **Result::Err**: begin() mode must be a String: deferred, immediate, or exclusive — *Fix: Pass one of the exact lowercase mode strings*
- **Result::Err**: begin() options supports only mode — *Fix: Remove unknown option keys*
- **Result::Err**: begin() options must be a map with optional mode — *Fix: Omit options or pass map { mode: \"immediate\" }*
- **Result::Err**: BEGIN failed: ... — *Fix: Ensure no transaction is already active; handle writer contention or configure busy_timeout_ms at connect()*
- **RuntimeError**: Invalid or closed SQLite connection — *Fix: Use an open connection handle from connect()*
- **RuntimeError**: Failed to lock connection: ... — *Fix: Ensure connection is not used concurrently in conflicting ways*

**See also:** `commit`, `rollback`

*Since v0.2.0*

---

#### `close`

```ntnt
close(conn: Connection) -> Bool
```

Close a SQLite database connection.

Removes the connection from the internal registry and releases the underlying SQLite resources. Returns true if the connection was found and closed, false otherwise. After closing, any further operations on the connection handle will fail.

**Parameters:**

- `conn` — A connection handle obtained from connect()

**Returns:** true if the connection was successfully closed, false otherwise

**Examples:**

```ntnt
close(db)  // => true  // Close an open connection
```

**Errors:**

- **TypeError**: Expected a SQLite connection handle — *Fix: Pass a valid connection handle from connect()*

**See also:** `connect`

*Since v0.2.0*

---

#### `commit`

```ntnt
commit(conn: Connection) -> Bool | Err
```

Commit the current transaction.

Makes the transaction's changes permanent. If no transaction is active, SQLite returns an error.

**Parameters:**

- `conn` — A connection handle with an active transaction

**Returns:** Plain true (not Ok(true)) on success, or Result::Err with a message if SQLite rejects the commit.

**Examples:**

```ntnt
commit(db)  // => true  // Commit the active transaction
```

**Errors:**

- **Result::Err**: COMMIT failed: ... — *Fix: Ensure a transaction was started with begin() before committing*
- **RuntimeError**: Invalid or closed SQLite connection — *Fix: Use an open connection handle from connect()*
- **RuntimeError**: Failed to lock connection: ... — *Fix: Ensure connection is not used concurrently in conflicting ways*

**See also:** `begin`, `rollback`

*Since v0.2.0*

---

#### `connect`

```ntnt
connect(path: String, options?: Map) -> Result<Connection, String>
```

Open a connection to a SQLite database.

Opens a file-based or in-memory SQLite database. Attempts WAL journal mode where supported (in-memory databases remain in memory journal mode) and enables foreign key enforcement. Legacy calls without busy_timeout_ms keep best-effort setup; explicit timeout calls return setup errors before registering a connection. Returns a handle for query/execute/transactions. Optional busy_timeout_ms sets the connection's lock-wait timeout before database setup. It must be an Int in 0..=2147483647; 0 disables waiting. Omitting options or passing map {} preserves the driver's default timeout (5000 ms). Invalid options return Result::Err before opening the database. Failure to apply a requested timeout or complete WAL/foreign-key setup under that explicit timeout returns Result::Err, not a connection.

**Parameters:**

- `path` — File path to the database, or ":memory:" for an in-memory database
- `options` — Optional map with busy_timeout_ms: Int (0..=2147483647); no other keys are accepted

**Returns:** Result containing a connection handle map on success, or an error string on failure

**Examples:**

```ntnt
connect(":memory:")  // => Result::Ok(connection)  // Open in-memory database
connect("app.db")  // => Result::Ok(connection)  // Open file-based database
connect("app.db", map { busy_timeout_ms: 5000 })  // => Result::Ok(connection)  // Set the lock-wait timeout
```

**Errors:**

- **Result::Err**: connect() busy_timeout_ms must be an Int in 0..=2147483647 — *Fix: Use an integer millisecond timeout within the supported range*
- **Result::Err**: connect() options supports only busy_timeout_ms — *Fix: Remove unknown option keys*
- **Result::Err**: connect() options must be a map with optional busy_timeout_ms — *Fix: Omit options or pass map { busy_timeout_ms: 5000 }*
- **TypeError**: connect() requires a database path string — *Fix: Pass a String path argument*

**Gotchas:**

- A busy timeout is not a guarantee that every lock conflict will wait; SQLite may return busy immediately to avoid deadlock

**See also:** `close`, `query`, `execute`

*Since v0.2.0*

---

#### `execute`

```ntnt
execute(conn: Connection, sql: String, params: Array) -> Result<Int, String>
```

Execute a SQL statement and return the number of affected rows.

Runs a parameterized INSERT, UPDATE, DELETE, or DDL statement against the database. Returns the count of rows affected by the operation. Use positional `?` placeholders for parameterized statements to prevent SQL injection.

**Parameters:**

- `conn` — A connection handle obtained from connect()
- `sql` — SQL statement string with optional `?` placeholders
- `params` — Array of strings, integers, finite floats, booleans or nulls, or unit for no parameters. Some and Ok bind the enclosed value; None and unit bind NULL. Err and non-scalar values return an error before execution.

**Returns:** Result containing the number of affected rows (Int) on success, or an error string on failure

**Examples:**

```ntnt
execute(db, "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)", [])  // => Result::Ok(0)  // Create table
execute(db, "INSERT INTO users (name) VALUES (?)", ["Alice"])  // => Result::Ok(1)  // Insert row
```

**Errors:**

- **TypeError**: execute() requires (connection, sql_string, params_array) — *Fix: Pass (connection, sql_string, params_array)*
- **RuntimeError**: Execute failed: ... — *Fix: Check SQL syntax, table/column names, and constraint violations*
- **RuntimeError**: Failed to lock connection: ... — *Fix: Ensure connection is not used concurrently in conflicting ways*

**See also:** `query`, `query_one`, `connect`

*Since v0.2.0*

---

#### `query`

```ntnt
query(conn: Connection, sql: String, params: Array) -> Result<Array<Map>, String>
```

Execute a SELECT query and return all matching rows.

Runs a parameterized SQL query against the database and returns all result rows as an array of maps. Each map represents a row with column names as keys. Use positional `?` placeholders for parameterized queries to prevent SQL injection.

**Parameters:**

- `conn` — A connection handle obtained from connect()
- `sql` — SQL query string with optional `?` placeholders
- `params` — Array of strings, integers, finite floats, booleans or nulls, or unit for no parameters. Some and Ok bind the enclosed value; None and unit bind NULL. Err and non-scalar values return an error before execution.

**Returns:** Result containing an Array of row Maps on success, or an error string on failure

**Examples:**

```ntnt
query(db, "SELECT * FROM users", [])  // => Result::Ok([...])  // Fetch all rows
query(db, "SELECT * FROM users WHERE id = ?", [1])  // => Result::Ok([...])  // Parameterized query
```

**Errors:**

- **TypeError**: query() requires (connection, sql_string, params_array) — *Fix: Pass (connection, sql_string, params_array)*
- **RuntimeError**: Query preparation failed: ... — *Fix: Check SQL syntax and table/column names*
- **RuntimeError**: Failed to lock connection: ... — *Fix: Ensure connection is not used concurrently in conflicting ways*

**Gotchas:**

- SQL NULL column values are returned as None, not Unit

**See also:** `query_one`, `execute`, `connect`

*Since v0.2.0*

---

#### `query_one`

```ntnt
query_one(conn: Connection, sql: String, params: Array) -> Result<Map | None, String>
```

Execute a SELECT query and return a single row.

Runs a parameterized SQL query expecting at most one result row. Returns the row as a map if found, or None if no rows match. Useful for lookups by primary key or unique constraint.

**Parameters:**

- `conn` — A connection handle obtained from connect()
- `sql` — SQL query string with optional `?` placeholders
- `params` — Array of strings, integers, finite floats, booleans or nulls, or unit for no parameters. Some and Ok bind the enclosed value; None and unit bind NULL. Err and non-scalar values return an error before execution.

**Returns:** Result containing a row Map if found, None if no match, or an error string on failure

**Examples:**

```ntnt
query_one(db, "SELECT * FROM users WHERE id = ?", [1])  // => Result::Ok({...})  // Fetch single row
query_one(db, "SELECT * FROM users WHERE id = ?", [999])  // => Result::Ok(None)  // No matching row
```

**Errors:**

- **TypeError**: query_one() requires (connection, sql_string, params_array) — *Fix: Pass (connection, sql_string, params_array)*
- **RuntimeError**: Query preparation failed: ... — *Fix: Check SQL syntax and table/column names*
- **RuntimeError**: Failed to lock connection: ... — *Fix: Ensure connection is not used concurrently in conflicting ways*

**Gotchas:**

- SQL NULL column values are returned as None, not Unit
- After `otherwise`, the value is a Map (row found) or None (no match). Use `is_none(user)` or `user == None` to check for no match — both work.

**See also:** `query`, `execute`, `connect`

*Since v0.2.0*

---

#### `rollback`

```ntnt
rollback(conn: Connection) -> Bool | Err
```

Roll back the current transaction.

Discards the transaction's changes. If no transaction is active, SQLite returns an error.

**Parameters:**

- `conn` — A connection handle with an active transaction

**Returns:** Plain true (not Ok(true)) on success, or Result::Err with a message if SQLite rejects the rollback.

**Examples:**

```ntnt
rollback(db)  // => true  // Roll back the active transaction
```

**Errors:**

- **Result::Err**: ROLLBACK failed: ... — *Fix: Ensure a transaction was started with begin() before rolling back*
- **RuntimeError**: Invalid or closed SQLite connection — *Fix: Use an open connection handle from connect()*
- **RuntimeError**: Failed to lock connection: ... — *Fix: Ensure connection is not used concurrently in conflicting ways*

**See also:** `begin`, `commit`

*Since v0.2.0*

---

## std/email

SMTP email sending with a log transport for development

```ntnt
import { configure_email, send_email, send_email_batch } from "std/email"
```

### Functions

| Function | Description |
|----------|-------------|
| [`configure_email`](#configure_email) | Configure the SMTP transport. Call once at startup, before send_email(). |
| [`send_email`](#send_email) | Send a single email through the configured transport. |
| [`send_email_batch`](#send_email_batch) | Send multiple emails, reusing one SMTP connection. |

#### `configure_email`

```ntnt
configure_email(config: Map<String, Any>) -> Unit
```

Configure the SMTP transport. Call once at startup, before send_email().

Config keys: "host" (required for smtp), "port" (default 587), "username", "password", "from" (required), "from_name", "tls" ("starttls" | "implicit" | "none"; defaults from the port — 465 is implicit, others STARTTLS), and "transport" ("smtp" | "log"). The log transport prints emails to stderr and reports them as sent — use it in development and tests. The NTNT_EMAIL_MODE env var ("log" or "smtp") overrides the configured transport. Map fields accept Some(x) and Ok(x); None omits a field. An Err or a wrong type rejects configuration. Supply both username and password or neither. SMTP TLS uses host CA roots (or SSL_CERT_FILE / SSL_CERT_DIR), never bundled roots. No usable host roots is a transport setup error before TCP contact. Trust is cached at first TLS use; restart NTNT after updating host trust. Log transport and explicit tls:"none" do not require a CA store.

**Parameters:**

- `config` — SMTP configuration map.

**Returns:** Unit

**Examples:**

```ntnt
configure_email(map { "host": "smtp.example.com", "from": "hello@myapp.com", "username": "u", "password": "p" })  // Production SMTP
configure_email(map { "transport": "log", "from": "dev@localhost" })  // Development: log emails instead of sending
```

**Errors:**

- **TypeError**: requires a \ — *Fix: Add \"from\": \"hello@myapp.com\" to the config*

**See also:** `send_email`, `send_email_batch`, `get_env`

*Since v0.4.12*

---

#### `send_email`

```ntnt
send_email(opts: Map<String, Any>) -> Result<Map<String, String>, String>
```

Send a single email through the configured transport.

Options: "to" (string or array, required), "subject" (required), "text" and/or "html" (at least one required — both sends a multipart message with a plain-text fallback), "cc", "bcc", "reply_to", and per-message "from" / "from_name" overrides. Returns Ok(map { "message_id", "transport" }) or Err(message). Invalid options and SMTP failures are Err values (use `otherwise` or match), not runtime errors. Fields and recipient entries accept Some(x) and Ok(x). None omits an optional field, not a list entry. An Err or invalid override fails only this message.

**Parameters:**

- `opts` — The email to send.

**Returns:** Ok with the generated message id, or Err with the failure reason.

**Examples:**

```ntnt
send_email(map { "to": "user@example.com", "subject": "Welcome!", "text": "Hello!" })  // Plain text email
send_email(map { "to": "user@example.com", "subject": "Welcome!", "html": template("emails/welcome.html", map { "name": name }), "text": "Welcome!" })  // HTML with text fallback
```

**Errors:**

- **RuntimeError**: configure_email() has not been called — *Fix: Call configure_email() at startup before sending*

**Gotchas:**

- Returns Err for bad addresses or SMTP failures instead of crashing — always handle the Result.

**See also:** `configure_email`, `send_email_batch`, `template`

*Since v0.4.12*

---

#### `send_email_batch`

```ntnt
send_email_batch(emails: Array<Map<String, Any>>) -> Result<Array<Any>, String>
```

Send multiple emails, reusing one SMTP connection.

Each entry takes the same options as send_email(). Returns Ok with an array of per-email results (each Ok(map) or Err(message), in input order); a hard Err is returned only when the transport itself cannot be set up. One bad email does not stop the rest.

**Parameters:**

- `emails` — Array of email option maps.

**Returns:** Ok(array of per-email results), or Err for transport setup failure.

**Examples:**

```ntnt
send_email_batch([map { "to": "a@x.co", "subject": "Hi", "text": "..." }, map { "to": "b@x.co", "subject": "Hi", "text": "..." }])  // Two emails, one connection
```

**See also:** `send_email`, `configure_email`

*Since v0.4.12*

---

## std/env

Environment variable access

```ntnt
import { get_env, args, cwd } from "std/env"
```

### Functions

| Function | Description |
|----------|-------------|
| [`args`](#args) | Returns command-line arguments as an array of strings. |
| [`cwd`](#cwd) | Returns the current working directory as a string. |
| [`get_env`](#get_env) | Gets an environment variable by name. |
| [`load_env`](#load_env) | Loads environment variables from a .env file. |

#### `args`

```ntnt
args() -> Array<String>
```

Returns command-line arguments as an array of strings.

The first element is the program name, followed by any arguments passed on the command line.

**Returns:** Array of argument strings

**Examples:**

```ntnt
args()  // => ["ntnt", "script.tnt", "--flag"]  // Program name and arguments
```

*Since v0.1.0*

---

#### `cwd`

```ntnt
cwd() -> String
```

Returns the current working directory as a string.

**Returns:** Absolute path of the current working directory

**Examples:**

```ntnt
cwd()  // => "/Users/dev/project"  // Current directory path
```

**Errors:**

- **RuntimeError**: Failed to get cwd — *Fix: Ensure the process has filesystem access*

*Since v0.1.0*

---

#### `get_env`

```ntnt
get_env(name: String) -> Option<String>
```

Gets an environment variable by name.

Returns Some(value) if the variable is set, or None if it is not defined in the current process environment. This API is independent of optional `std/secrets` providers and remains available when `NTNT_ENV=production`.

**Parameters:**

- `name` — The environment variable name

**Returns:** Option containing the value or None

**Examples:**

```ntnt
get_env("HOME")  // => Some("/Users/...")  // Get home directory
get_env("UNDEFINED_VAR")  // => None  // Missing variable
```

**See also:** `load_env`

*Since v0.1.0*

---

#### `load_env`

```ntnt
load_env(path: String) -> Result<Unit, String>
```

Loads environment variables from a .env file.

Reads the file line by line, parsing KEY=VALUE pairs. Lines starting with # are treated as comments and skipped. Variables are set in the current process environment. Loading `.env` files remains supported in production and is not replaced or restricted by optional `std/secrets`.

Assignments with an empty key or a NUL byte in the key or value are skipped with a stderr warning that gives the line number, not the contents.

Host runtime-policy keys are reserved and skipped with one stderr warning per key, while the rest of the file still loads: NTNT_PROCESS_ENABLE, NTNT_PROCESS_ALLOW, NTNT_SSRF_PROTECTION, NTNT_ALLOW_LOCALHOST, NTNT_ALLOW_PRIVATE_IPS, NTNT_BLOCKED_HOSTS, NTNT_NET_ALLOW_PRIVATE, NTNT_NETMON_ENABLE, and every NTNT_SECRETS_* key (matched case-insensitively). Set them in the environment that starts ntnt. NTNT_ENV is not reserved.

When the file sets NTNT_ENV to a value that differs from the value in the environment that starts ntnt, load_env warns once per process on stderr and names both values. If the host leaves NTNT_ENV unset, or the file sets the same value, load_env stays quiet even when several files are loaded.

**Parameters:**

- `path` — Path to the .env file

**Returns:** Result indicating success or file read error

**Examples:**

```ntnt
load_env(".env")  // Load default .env file
load_env(".env.local")  // Load environment-specific file
```

**Gotchas:**

- Reserved runtime-policy keys in the file are ignored with a warning; process execution and fetch() SSRF policy come from the environment that starts ntnt
- Changing NTNT_ENV from the host's startup value is reported with one warning per process

**See also:** `get_env`

*Since v0.2.0*

---

## std/fs

File system operations: reading, writing, and directory management

```ntnt
import { write_file_atomic, temp_file, temp_dir } from "std/fs"
```

### Functions

| Function | Description |
|----------|-------------|
| [`access`](#access) | Unix real-ID access check: empty mode checks existence; nonrepeating r/w/x combinations check access. Advisory and TOCTOU-prone, not permission to open. |
| [`append_file`](#append_file) | Append a string to the end of a file, creating it if it does not exist. |
| [`chmod`](#chmod) | Unix chmod follows terminal symlinks, accepts 0..511. Not a race-free authorization operation. |
| [`chown`](#chown) | Unix chown follows terminal symlinks. IDs exclude negative values and all-ones sentinel. OS may clear set-ID bits. |
| [`copy`](#copy) | Copy a file to a new location, returning the number of bytes copied. |
| [`exists`](#exists) | Check whether a file or directory exists at the given path. |
| [`file_permissions`](#file_permissions) | Unix lstat returns mode (including special bits), uid, gid, is_symlink, is_file and is_dir. |
| [`file_size`](#file_size) | Get the size of a file in bytes. |
| [`file_stat`](#file_stat) | Get filesystem metadata for a file or directory. |
| [`is_dir`](#is_dir) | Check whether the path points to a directory. |
| [`is_file`](#is_file) | Check whether the path points to a regular file. |
| [`lstat`](#lstat) | Inspect without following the terminal symlink: size, is_file, is_dir, is_symlink, modified and created (Unix seconds, 0 if unavailable, matching file_stat). |
| [`mkdir`](#mkdir) | Create a single directory. |
| [`mkdir_all`](#mkdir_all) | Create a directory and all missing parent directories. |
| [`mkdir_private`](#mkdir_private) | Unix single directory creation, default mode 448 restricted by umask; existing entries fail. |
| [`read_bytes`](#read_bytes) | Read a file as raw bytes, or seek directly to a byte range. |
| [`read_file`](#read_file) | Read the entire contents of a file as a UTF-8 string. |
| [`read_link`](#read_link) | Return the exact symlink target without canonicalization. Non-UTF8 targets and non-symlinks return Err. |
| [`readdir`](#readdir) | List the entries of a directory. |
| [`remove`](#remove) | Remove a file from the filesystem. |
| [`remove_dir`](#remove_dir) | Remove an empty directory. |
| [`remove_dir_all`](#remove_dir_all) | Recursively remove a directory and all of its contents. |
| [`rename`](#rename) | Rename or move a file or directory. |
| [`symlink`](#symlink) | Create a symlink without replacement. Kind defaults to file; file or dir is required on Windows. Permission or Windows privilege denial returns Err. |
| [`sync_dir`](#sync_dir) | Unix directory descriptor sync. OS/filesystem durability semantics apply; no physical-media guarantee. |
| [`sync_file`](#sync_file) | Sync an existing regular file descriptor. Unix rejects terminal symlinks and special files; non-Unix terminal links follow OS open semantics. |
| [`temp_close`](#temp_close) | Close all aliases and remove the owned path. Success is idempotent; cleanup failure remains a terminal Err on repeated close, with no automatic retry. At most 128 live resources. Aliases share identity; JSON/task/channel transfer is rejected. Explicit close is recommended; last-owner Drop and runtime shutdown are best-effort safety nets, not crash guarantees. Callers must not replace owned paths or their ancestors; recursive cleanup does not follow interior symlinks. |
| [`temp_dir`](#temp_dir) | Create an owned directory. Options: trusted parent and separator/colon/NUL-free prefix. Unix mode 0700 under umask; other platforms use OS ACL rules. At most 128 live resources. Aliases share identity; JSON/task/channel transfer is rejected. Explicit close is recommended; last-owner Drop and runtime shutdown are best-effort safety nets, not crash guarantees. Callers must not replace owned paths or their ancestors; recursive cleanup does not follow interior symlinks. |
| [`temp_file`](#temp_file) | Create an owned private file. Options: trusted parent and separator/colon/NUL-free prefix. Unix mode 0600 under umask; other platforms use OS ACL rules. At most 128 live resources. Aliases share identity; JSON/task/channel transfer is rejected. Explicit close is recommended; last-owner Drop and runtime shutdown are best-effort safety nets, not crash guarantees. Callers must not replace owned paths or their ancestors; recursive cleanup does not follow interior symlinks. |
| [`temp_path`](#temp_path) | Expose the open owned path for filesystem APIs. Closed and non-UTF8 paths return Err. At most 128 live resources. Aliases share identity; JSON/task/channel transfer is rejected. Explicit close is recommended; last-owner Drop and runtime shutdown are best-effort safety nets, not crash guarantees. Callers must not replace owned paths or their ancestors; recursive cleanup does not follow interior symlinks. |
| [`write_bytes`](#write_bytes) | Write up to 16 MiB of validated bytes, creating or truncating with ordinary symlink semantics. |
| [`write_file`](#write_file) | Write a string to a file, creating or overwriting it. |
| [`write_file_atomic`](#write_file_atomic) | Atomically replace a file using an owned same-parent temporary inode and rename. Default sync:true syncs file and parent on Unix. Non-Unix requires sync:false and no mode. Unix mode defaults to 0600, restricted by umask at creation; explicit broader mode also exposes staging. Replaces terminal symlinks, uses a new inode, and does not preserve ownership or ACLs. Destination NUL is rejected before staging, including before Windows FFI publication. Trusted ancestors and filesystem rename guarantees are required; this is not race-free path authorization. Err distinguishes unpublished failure (including cleanup failure) from published durability_uncertain. |
| [`write_file_exclusive`](#write_file_exclusive) | Unix exclusive creation with initial mode (default 384, restricted by umask) and sync (default true). Options are mode and sync only. Trusted ancestors required. Never removes a partially written file. |

#### `access`

```ntnt
access(path: String, mode: String) -> Result<Bool, String>
```

Unix real-ID access check: empty mode checks existence; nonrepeating r/w/x combinations check access. Advisory and TOCTOU-prone, not permission to open.

Errors use invalid_argument:, already_exists:, unsupported: or io: classes. Unix-only operations return unsupported before mutation on other platforms.

**Parameters:**

- `path` — Filesystem path with trusted ancestors; NUL is rejected.
- `mode` — Empty for existence or a nonrepeating r/w/x combination; real-ID semantics.

**Examples:**

```ntnt
access("local-data", "r")  // Inspect Result before continuing
```

*Since v0.5.4*

---

#### `append_file`

```ntnt
append_file(path: String, content: String) -> Result<Unit, String>
```

Append a string to the end of a file, creating it if it does not exist.

Opens the file in append mode and writes the content at the end. If the file does not exist it is created. Existing content is preserved.

**Parameters:**

- `path` — The filesystem path to append to.
- `content` — The string content to append.

**Returns:** Result<Unit, String> Ok on success, or Err with error message.

**Examples:**

```ntnt
append_file("log.txt", "new line\n")  // => Ok(())  // Append to file
```

**Errors:**

- **TypeError**: append_file() requires path and content strings — *Fix: Pass two String arguments*

**See also:** `write_file`, `read_file`

*Since v0.1.0*

---

#### `chmod`

```ntnt
chmod(path: String, mode: Int) -> Result<Unit, String>
```

Unix chmod follows terminal symlinks, accepts 0..511. Not a race-free authorization operation.

Errors use invalid_argument:, already_exists:, unsupported: or io: classes. Unix-only operations return unsupported before mutation on other platforms.

**Parameters:**

- `path` — Filesystem path with trusted ancestors; NUL is rejected.
- `mode` — Integer 0..511; special bits rejected.

**Examples:**

```ntnt
chmod("local-data", 384)  // Inspect Result before continuing
```

*Since v0.5.4*

---

#### `chown`

```ntnt
chown(path: String, uid: Int, gid: Int) -> Result<Unit, String>
```

Unix chown follows terminal symlinks. IDs exclude negative values and all-ones sentinel. OS may clear set-ID bits.

Errors use invalid_argument:, already_exists:, unsupported: or io: classes. Unix-only operations return unsupported before mutation on other platforms.

**Parameters:**

- `path` — Filesystem path with trusted ancestors; NUL is rejected.
- `uid` — Nonnegative OS user ID excluding the all-ones sentinel.
- `gid` — Nonnegative OS group ID excluding the all-ones sentinel.

**Examples:**

```ntnt
chown("local-data", 1000, 1000)  // Inspect Result before continuing
```

*Since v0.5.4*

---

#### `copy`

```ntnt
copy(from: String, to: String, options?: Map<String, Any>) -> Result<Int, String>
```

Copy a file to a new location, returning the number of bytes copied.

Copies the file at `from` to the path `to`. If the destination file already exists it is overwritten. The source must be a regular file. With append enabled, stream the source onto the end of the destination, creating it if missing. Appending a file to itself fails, even through a link. A new destination is published only on success. An existing destination can contain a partial append on failure.

**Parameters:**

- `from` — The filesystem path of the source file.
- `to` — The filesystem path for the destination copy.
- `options` — Optional map with append Bool (default false).

**Returns:** Result<Int, String> Ok with byte count copied, or Err with error message.

**Examples:**

```ntnt
copy("src.txt", "dst.txt")  // => Ok(1024)  // Copy file and get byte count
copy("part.bin", "whole.bin", map { "append": true })  // => Ok(1024)  // Append a part and return its byte count
```

**Errors:**

- **TypeError**: copy() requires two string paths — *Fix: Pass two String arguments*

**See also:** `rename`, `write_file`, `read_file`

*Since v0.1.0*

---

#### `exists`

```ntnt
exists(path: String) -> Bool
```

Check whether a file or directory exists at the given path.

Returns true if a filesystem entry (file, directory, or symlink) exists at the specified path, false otherwise.

**Parameters:**

- `path` — The filesystem path to check.

**Returns:** Bool True if the path exists, false otherwise.

**Examples:**

```ntnt
exists("/tmp")  // => true  // Check path existence
```

**Errors:**

- **TypeError**: exists() requires a string path — *Fix: Pass a String argument*

**See also:** `is_file`, `is_dir`

*Since v0.1.0*

---

#### `file_permissions`

```ntnt
file_permissions(path: String) -> Result<Map<String, Any>, String>
```

Unix lstat returns mode (including special bits), uid, gid, is_symlink, is_file and is_dir.

Errors use invalid_argument:, already_exists:, unsupported: or io: classes. Unix-only operations return unsupported before mutation on other platforms.

**Parameters:**

- `path` — Filesystem path with trusted ancestors; NUL is rejected.

**Examples:**

```ntnt
file_permissions("local-data")  // Inspect Result before continuing
```

*Since v0.5.4*

---

#### `file_size`

```ntnt
file_size(path: String) -> Result<Int, String>
```

Get the size of a file in bytes.

Returns the length in bytes of the file at the given path by reading its filesystem metadata. Fails if the path does not exist or is not accessible.

**Parameters:**

- `path` — The filesystem path to query.

**Returns:** Result<Int, String> Ok with file size in bytes, or Err with error message.

**Examples:**

```ntnt
file_size("data.txt")  // => Ok(256)  // Get file size in bytes
```

**Errors:**

- **TypeError**: file_size() requires a string path — *Fix: Pass a String argument*

**See also:** `exists`, `is_file`, `read_file`

*Since v0.1.0*

---

#### `file_stat`

```ntnt
file_stat(path: String) -> Result<Map, String>
```

Get filesystem metadata for a file or directory.

Returns a map with size (bytes), modified (unix timestamp, 0 if unavailable), created (unix timestamp, 0 if unavailable), is_file, and is_dir fields. Useful for cache busting, conditional processing, and file management.

**Parameters:**

- `path` — The filesystem path to query.

**Returns:** Result<Map, String> Ok with metadata map, or Err with error message.

**Examples:**

```ntnt
file_stat("styles.css")  // => Ok(map { "size": 1234, "modified": 1773882626, "created": 1773800000, "is_file": true, "is_dir": false })  // Get file metadata
```

**Errors:**

- **TypeError**: file_stat() requires a string path — *Fix: Pass a String argument*

**See also:** `file_size`, `exists`, `is_file`, `is_dir`

*Since v0.4.6*

---

#### `is_dir`

```ntnt
is_dir(path: String) -> Bool
```

Check whether the path points to a directory.

Returns true only if the path exists and is a directory.

**Parameters:**

- `path` — The filesystem path to check.

**Returns:** Bool True if the path is a directory, false otherwise.

**Examples:**

```ntnt
is_dir("/tmp")  // => true  // Check if path is a directory
```

**Errors:**

- **TypeError**: is_dir() requires a string path — *Fix: Pass a String argument*

**See also:** `is_file`, `exists`

*Since v0.1.0*

---

#### `is_file`

```ntnt
is_file(path: String) -> Bool
```

Check whether the path points to a regular file.

Returns true only if the path exists and is a regular file (not a directory or symlink to a directory).

**Parameters:**

- `path` — The filesystem path to check.

**Returns:** Bool True if the path is a regular file, false otherwise.

**Examples:**

```ntnt
is_file("config.tnt")  // => true  // Check if path is a file
```

**Errors:**

- **TypeError**: is_file() requires a string path — *Fix: Pass a String argument*

**See also:** `is_dir`, `exists`

*Since v0.1.0*

---

#### `lstat`

```ntnt
lstat(path: String) -> Result<Map<String, Any>, String>
```

Inspect without following the terminal symlink: size, is_file, is_dir, is_symlink, modified and created (Unix seconds, 0 if unavailable, matching file_stat).

**Parameters:**

- `path` — Path whose terminal entry is inspected without following it.

**Examples:**

```ntnt
lstat("example.bin")  // Inspect file or symlink metadata
```

*Since v0.5.4*

---

#### `mkdir`

```ntnt
mkdir(path: String) -> Result<Unit, String>
```

Create a single directory.

Creates the directory at the given path. The parent directory must already exist. Fails if the directory already exists or if the parent is missing. Use mkdir_all to create intermediate directories automatically.

**Parameters:**

- `path` — The filesystem path for the new directory.

**Returns:** Result<Unit, String> Ok on success, or Err with error message.

**Examples:**

```ntnt
mkdir("new_dir")  // => Ok(())  // Create a directory
```

**Errors:**

- **TypeError**: mkdir() requires a string path — *Fix: Pass a String argument*

**See also:** `mkdir_all`, `remove_dir`, `readdir`

*Since v0.1.0*

---

#### `mkdir_all`

```ntnt
mkdir_all(path: String) -> Result<Unit, String>
```

Create a directory and all missing parent directories.

Recursively creates directories along the given path. If the directory already exists, this is not an error. Equivalent to `mkdir -p` on Unix.

**Parameters:**

- `path` — The filesystem path for the new directory tree.

**Returns:** Result<Unit, String> Ok on success, or Err with error message.

**Examples:**

```ntnt
mkdir_all("a/b/c")  // => Ok(())  // Create nested directories
```

**Errors:**

- **TypeError**: mkdir_all() requires a string path — *Fix: Pass a String argument*

**See also:** `mkdir`, `remove_dir_all`, `readdir`

*Since v0.1.0*

---

#### `mkdir_private`

```ntnt
mkdir_private(path: String, mode?: Int) -> Result<Unit, String>
```

Unix single directory creation, default mode 448 restricted by umask; existing entries fail.

Errors use invalid_argument:, already_exists:, unsupported: or io: classes. Unix-only operations return unsupported before mutation on other platforms.

**Parameters:**

- `path` — Filesystem path with trusted ancestors; NUL is rejected.
- `mode` — Optional integer 0..511, default 448; restricted by inherited umask.

**Examples:**

```ntnt
mkdir_private("local-data")  // Inspect Result before continuing
```

*Since v0.5.4*

---

#### `read_bytes`

```ntnt
read_bytes(path: String, options?: Map<String, Any>) -> Result<Array<Int>, String>
```

Read a file as raw bytes, or seek directly to a byte range.

Opens the file at the given path and returns its contents as an array of integers (0-255), one per byte. Useful for binary files that are not valid UTF-8. Without options the entire file is read. With options the result stops at length or EOF, whichever comes first. Starting at or beyond EOF, or requesting zero bytes, returns Ok([]).

**Parameters:**

- `path` — The filesystem path to the file to read.
- `options` — Optional map with required length and zero-based offset (default 0), both non-negative Int byte counts.

**Returns:** Result<Array<Int>, String> Ok with array of byte values, or Err with error message.

**Examples:**

```ntnt
read_bytes("data.bin")  // => Ok([72, 101, 108, 108, 111])  // Read binary file as byte array
read_bytes("data.bin", map { "offset": 1, "length": 2 })  // => Ok([101, 108])  // Read two bytes starting at the second byte
```

**Errors:**

- **TypeError**: read_bytes() requires a string path — *Fix: Pass a String argument*

**See also:** `read_file`, `write_file`, `file_size`

*Since v0.1.0*

---

#### `read_file`

```ntnt
read_file(path: String) -> Result<String, String>
```

Read the entire contents of a file as a UTF-8 string.

Opens the file at the given path and returns its contents. The file must be valid UTF-8. Returns a Result wrapping the file content on success or an error message on failure.

**Parameters:**

- `path` — The filesystem path to the file to read.

**Returns:** Result<String, String> Ok with file contents, or Err with error message.

**Examples:**

```ntnt
read_file("hello.txt")  // => Ok("Hello, world!")  // Read file contents
```

**Errors:**

- **TypeError**: read_file() requires a string path — *Fix: Pass a String argument*

**See also:** `read_bytes`, `write_file`, `exists`

*Since v0.1.0*

---

#### `read_link`

```ntnt
read_link(path: String) -> Result<String, String>
```

Return the exact symlink target without canonicalization. Non-UTF8 targets and non-symlinks return Err.

**Parameters:**

- `path` — Symlink whose exact target should be read.

**Examples:**

```ntnt
read_link("example-link")  // Read the target without canonicalizing it
```

*Since v0.5.4*

---

#### `readdir`

```ntnt
readdir(path: String) -> Result<Array<String>, String>
```

List the entries of a directory.

Returns an array of full path strings for every entry in the directory. The order is filesystem-dependent and not guaranteed to be sorted. Entries that cannot be read are silently skipped.

**Parameters:**

- `path` — The filesystem path to the directory to list.

**Returns:** Result<Array<String>, String> Ok with array of entry paths, or Err with error message.

**Examples:**

```ntnt
readdir(".")  // => Ok(["./file.tnt", "./lib"])  // List directory entries
```

**Errors:**

- **TypeError**: readdir() requires a string path — *Fix: Pass a String argument*

**See also:** `mkdir`, `is_dir`, `exists`

*Since v0.1.0*

---

#### `remove`

```ntnt
remove(path: String) -> Result<Unit, String>
```

Remove a file from the filesystem.

Deletes the file at the given path. Fails if the path does not exist or points to a directory. Use remove_dir or remove_dir_all for directories.

**Parameters:**

- `path` — The filesystem path to the file to remove. In a task, relative paths use the script directory without a working-directory fallback. Use an absolute path to select another directory.

**Returns:** Result<Unit, String> Ok on success, or Err with error message.

**Examples:**

```ntnt
remove("temp.txt")  // => Ok(())  // Delete a file
```

**Errors:**

- **TypeError**: remove() requires a string path — *Fix: Pass a String argument*

**See also:** `remove_dir`, `remove_dir_all`, `exists`

*Since v0.1.0*

---

#### `remove_dir`

```ntnt
remove_dir(path: String) -> Result<Unit, String>
```

Remove an empty directory.

Deletes the directory at the given path. The directory must be empty; if it contains any entries the operation will fail. Use remove_dir_all to recursively remove a directory and its contents.

**Parameters:**

- `path` — The filesystem path to the empty directory to remove. In a task, relative paths use the script directory without a working-directory fallback. Use an absolute path to select another directory.

**Returns:** Result<Unit, String> Ok on success, or Err with error message.

**Examples:**

```ntnt
remove_dir("empty_dir")  // => Ok(())  // Remove an empty directory
```

**Errors:**

- **TypeError**: remove_dir() requires a string path — *Fix: Pass a String argument*

**See also:** `remove_dir_all`, `remove`, `mkdir`

*Since v0.1.0*

---

#### `remove_dir_all`

```ntnt
remove_dir_all(path: String) -> Result<Unit, String>
```

Recursively remove a directory and all of its contents.

Deletes the directory at the given path along with every file and subdirectory it contains. Use with caution as this operation is irreversible.

**Parameters:**

- `path` — The filesystem path to the directory to remove recursively. In a task, relative paths use the script directory without a working-directory fallback. Use an absolute path to select another directory.

**Returns:** Result<Unit, String> Ok on success, or Err with error message.

**Examples:**

```ntnt
remove_dir_all("build")  // => Ok(())  // Remove directory tree
```

**Errors:**

- **TypeError**: remove_dir_all() requires a string path — *Fix: Pass a String argument*

**See also:** `remove_dir`, `remove`, `mkdir_all`

*Since v0.1.0*

---

#### `rename`

```ntnt
rename(from: String, to: String) -> Result<Unit, String>
```

Rename or move a file or directory.

Renames the filesystem entry at `from` to the path `to`. This can also be used to move entries across directories on the same filesystem. Fails if the source does not exist or the destination's parent directory is missing.

**Parameters:**

- `from` — The current filesystem path.
- `to` — The desired new filesystem path.

**Returns:** Result<Unit, String> Ok on success, or Err with error message.

**Examples:**

```ntnt
rename("old.txt", "new.txt")  // => Ok(())  // Rename a file
```

**Errors:**

- **TypeError**: rename() requires two string paths — *Fix: Pass two String arguments*

**See also:** `copy`, `remove`, `exists`

*Since v0.1.0*

---

#### `symlink`

```ntnt
symlink(target: String, path: String, kind?: String) -> Result<Unit, String>
```

Create a symlink without replacement. Kind defaults to file; file or dir is required on Windows. Permission or Windows privilege denial returns Err.

**Parameters:**

- `target` — Target string stored by the symlink.
- `path` — New link path in a trusted parent; existing entries are never replaced.
- `kind` — Optional file (default) or dir, used for Windows symlink creation.

**Examples:**

```ntnt
symlink("example.bin", "example-link", "file")  // Create a file symlink; handle OS privilege errors
```

*Since v0.5.4*

---

#### `sync_dir`

```ntnt
sync_dir(path: String) -> Result<Unit, String>
```

Unix directory descriptor sync. OS/filesystem durability semantics apply; no physical-media guarantee.

Errors use invalid_argument:, already_exists:, unsupported: or io: classes. Unix-only operations return unsupported before mutation on other platforms.

**Parameters:**

- `path` — Filesystem path with trusted ancestors; NUL is rejected.

**Examples:**

```ntnt
sync_dir("local-data")  // Inspect Result before continuing
```

*Since v0.5.4*

---

#### `sync_file`

```ntnt
sync_file(path: String) -> Result<Unit, String>
```

Sync an existing regular file descriptor. Unix rejects terminal symlinks and special files; non-Unix terminal links follow OS open semantics.

Errors use invalid_argument:, already_exists:, unsupported: or io: classes. Unix-only operations return unsupported before mutation on other platforms.

**Parameters:**

- `path` — Filesystem path with trusted ancestors; NUL is rejected.

**Examples:**

```ntnt
sync_file("local-data")  // Inspect Result before continuing
```

*Since v0.5.4*

---

#### `temp_close`

```ntnt
temp_close(resource: TempFile | TempDir) -> Result<Unit, String>
```

Close all aliases and remove the owned path. Success is idempotent; cleanup failure remains a terminal Err on repeated close, with no automatic retry. At most 128 live resources. Aliases share identity; JSON/task/channel transfer is rejected. Explicit close is recommended; last-owner Drop and runtime shutdown are best-effort safety nets, not crash guarantees. Callers must not replace owned paths or their ancestors; recursive cleanup does not follow interior symlinks.

**Parameters:**

- `resource` — A native TempFile or TempDir, including a closed alias.

**Examples:**

```ntnt
temp_close(resource)  // Invalidate aliases and clean up the owned path
```

*Since v0.5.4*

---

#### `temp_dir`

```ntnt
temp_dir(options?: Map<String, Any>) -> Result<TempDir, String>
```

Create an owned directory. Options: trusted parent and separator/colon/NUL-free prefix. Unix mode 0700 under umask; other platforms use OS ACL rules. At most 128 live resources. Aliases share identity; JSON/task/channel transfer is rejected. Explicit close is recommended; last-owner Drop and runtime shutdown are best-effort safety nets, not crash guarantees. Callers must not replace owned paths or their ancestors; recursive cleanup does not follow interior symlinks.

**Parameters:**

- `options` — Optional trusted parent String and separator/colon/NUL-free prefix String.

**Examples:**

```ntnt
temp_dir()  // Create an owned directory; explicitly temp_close after use
```

*Since v0.5.4*

---

#### `temp_file`

```ntnt
temp_file(options?: Map<String, Any>) -> Result<TempFile, String>
```

Create an owned private file. Options: trusted parent and separator/colon/NUL-free prefix. Unix mode 0600 under umask; other platforms use OS ACL rules. At most 128 live resources. Aliases share identity; JSON/task/channel transfer is rejected. Explicit close is recommended; last-owner Drop and runtime shutdown are best-effort safety nets, not crash guarantees. Callers must not replace owned paths or their ancestors; recursive cleanup does not follow interior symlinks.

**Parameters:**

- `options` — Optional trusted parent String and separator/colon/NUL-free prefix String.

**Examples:**

```ntnt
temp_file()  // Create an owned file; use temp_path and explicitly temp_close
```

*Since v0.5.4*

---

#### `temp_path`

```ntnt
temp_path(resource: TempFile | TempDir) -> Result<String, String>
```

Expose the open owned path for filesystem APIs. Closed and non-UTF8 paths return Err. At most 128 live resources. Aliases share identity; JSON/task/channel transfer is rejected. Explicit close is recommended; last-owner Drop and runtime shutdown are best-effort safety nets, not crash guarantees. Callers must not replace owned paths or their ancestors; recursive cleanup does not follow interior symlinks.

**Parameters:**

- `resource` — An open native TempFile or TempDir.

**Examples:**

```ntnt
temp_path(resource)  // Get the owned UTF-8 path
```

*Since v0.5.4*

---

#### `write_bytes`

```ntnt
write_bytes(path: String, content: Array<Int>) -> Result<Unit, String>
```

Write up to 16 MiB of validated bytes, creating or truncating with ordinary symlink semantics.

Errors use invalid_argument:, already_exists:, unsupported: or io: classes. Unix-only operations return unsupported before mutation on other platforms.

**Parameters:**

- `path` — Filesystem path with trusted ancestors; NUL is rejected. Relative paths start in the working directory, including in tasks.
- `content` — Integer bytes 0..255, maximum 16 MiB; validated before opening.

**Examples:**

```ntnt
write_bytes("local-data", [0, 255])  // Inspect Result before continuing
```

*Since v0.5.4*

---

#### `write_file`

```ntnt
write_file(path: String, content: String) -> Result<Unit, String>
```

Write a string to a file, creating or overwriting it.

Writes the given content to the file at path. If the file already exists it is truncated and overwritten. If it does not exist it is created. Parent directories must already exist.

**Parameters:**

- `path` — The filesystem path to write to.
- `content` — The string content to write.

**Returns:** Result<Unit, String> Ok on success, or Err with error message.

**Examples:**

```ntnt
write_file("out.txt", "hello")  // => Ok(())  // Write string to file
```

**Errors:**

- **TypeError**: write_file() requires path and content strings — *Fix: Pass two String arguments*

**See also:** `read_file`, `append_file`, `copy`

*Since v0.1.0*

---

#### `write_file_atomic`

```ntnt
write_file_atomic(path: String, content: String | Array<Int>, options?: Map<String, Any>) -> Result<Unit, String>
```

Atomically replace a file using an owned same-parent temporary inode and rename. Default sync:true syncs file and parent on Unix. Non-Unix requires sync:false and no mode. Unix mode defaults to 0600, restricted by umask at creation; explicit broader mode also exposes staging. Replaces terminal symlinks, uses a new inode, and does not preserve ownership or ACLs. Destination NUL is rejected before staging, including before Windows FFI publication. Trusted ancestors and filesystem rename guarantees are required; this is not race-free path authorization. Err distinguishes unpublished failure (including cleanup failure) from published durability_uncertain.

**Parameters:**

- `path` — Destination in a trusted existing parent directory. Relative paths start in the working directory, including in tasks.
- `content` — UTF-8 text or checked integer bytes in 0..255.
- `options` — Optional mode 0..511 and sync Bool (default true); non-Unix requires sync:false without mode.

**Examples:**

```ntnt
write_file_atomic("example.bin", [0, 255], map { "sync": false })  // Publish bytes with portable atomic visibility
```

*Since v0.5.4*

---

#### `write_file_exclusive`

```ntnt
write_file_exclusive(path: String, content: String | Array<Int>, options?: Map<String, Any>) -> Result<Unit, String>
```

Unix exclusive creation with initial mode (default 384, restricted by umask) and sync (default true). Options are mode and sync only. Trusted ancestors required. Never removes a partially written file.

Errors use invalid_argument:, already_exists:, unsupported: or io: classes. Unix-only operations return unsupported before mutation on other platforms.

**Parameters:**

- `path` — Filesystem path with trusted ancestors; NUL is rejected. Relative paths start in the working directory, including in tasks.
- `content` — Exact UTF-8 String or checked integer bytes; maximum 16 MiB.
- `options` — Optional mode (0..511, default 384) and sync (Bool, default true).

**Examples:**

```ntnt
write_file_exclusive("local-data", [0, 255])  // Inspect Result before continuing
```

*Since v0.5.4*

---

## std/http

HTTP client for making requests to external services

```ntnt
import { probe_fetch, fetch, download } from "std/http"
```

### Functions

| Function | Description |
|----------|-------------|
| [`Cache`](#cache) | Create a response cache with a time-to-live (TTL) in seconds. |
| [`cache_clear`](#cache_clear) | Remove all cached responses from a cache. |
| [`cache_delete`](#cache_delete) | Remove a cached response for a specific URL. |
| [`cache_fetch`](#cache_fetch) | Fetch a URL using a cache, returning a cached response if available. |
| [`download`](#download) | Stream an HTTP response to a file and promote it atomically. |
| [`fetch`](#fetch) | Make an HTTP request to a URL. |
| [`probe_fetch`](#probe_fetch) | Perform a fresh direct HTTP/1.1 GET monitoring sample; never follow redirects, use proxies/pools, retry addresses, or replay HTTP. Select only the first address from the existing SSRF-approved DNS set (a failed first address is terminal). Options: url, timeout_ms (default 30000; Int 1..60000), optional start_deadline_ms (UTC epoch ms) and start_monotonic_deadline_ms (std/time monotonic_now origin). Start authorization is checked after DNS/socket setup immediately before TCP connect, the first target contact (SYN), not the later HTTP write. Expiry returns exactly start_deadline_expired. This is userspace check-adjacent-syscall timing, not a guarantee about NIC wire time. Once contact is authorized, TLS and response may complete after the start deadline, subject to the independent timeout budget. sample_started_at_ms records the first connect attempt, sample_finished_at_ms the completed response; these UTC timestamps are not admission/queue timestamps. TLS verifies against host CA roots and the hostname, without bundled roots. SSL_CERT_FILE / SSL_CERT_DIR override host discovery. Trust is cached at first TLS use; restart NTNT after updates. Initial local OS/filesystem trust discovery is synchronous and cannot be interrupted by the network timeout budget. Existing HTTP SSRF policy applies; disabling SSRF protection rejects this probe API rather than bypassing validation. GET is the only method; redirect:manual/follow_redirects:false are optional. All other fetch options, credentials, headers, and Secret values are rejected. Timeout includes DNS, setup, connect, TLS and response. At most 16 complete probes run concurrently. Blocking system DNS can outlive caller waiting, but its worker cannot connect; at most 16 DNS workers run simultaneously, including timed-out workers. Probe or resolver saturation returns an error without target contact. Body bytes and decoded UTF-8 are capped by NTNT_MAX_RESPONSE_SIZE (default 50 MiB). |

#### `Cache`

```ntnt
Cache(ttl_seconds: Int) -> Map
```

Create a response cache with a time-to-live (TTL) in seconds.

Returns a cache object (Map) that can be used with cache_fetch, cache_delete, and cache_clear to cache HTTP responses. Cached entries automatically expire after the specified TTL. The cache object contains an internal _cache_id field.

**Parameters:**

- `ttl_seconds` — The default time-to-live for cached entries, in seconds

**Returns:** Map containing a _cache_id field for use with cache helper functions

**Examples:**

```ntnt
Cache(300)  // => {_cache_id: 1}  // Create a cache with 5-minute TTL
```

**Errors:**

- **TypeError**: Cache() requires TTL in seconds (integer) — *Fix: Pass an Int value for the TTL*

**See also:** `cache_fetch`, `cache_delete`, `cache_clear`

*Since v0.1.0*

---

#### `cache_clear`

```ntnt
cache_clear(cache_obj: Map) -> Unit
```

Remove all cached responses from a cache.

Evicts every entry from the specified cache object, regardless of TTL. This is the internal function backing cache.clear() method calls.

**Parameters:**

- `cache_obj` — A cache object created by Cache()

**Returns:** Unit

**Examples:**

```ntnt
cache_clear(my_cache)  // => ()  // Clear all cached responses
```

**Errors:**

- **TypeError**: Invalid cache object — *Fix: Pass a cache object created by Cache()*
- **TypeError**: Expected cache object — *Fix: First argument must be a Map with _cache_id*

**See also:** `Cache`, `cache_fetch`, `cache_delete`

*Since v0.1.0*

---

#### `cache_delete`

```ntnt
cache_delete(cache_obj: Map, url: String) -> Unit
```

Remove a cached response for a specific URL.

Evicts all redirect-policy variants for the given URL, if present. This is the internal function backing cache.delete() method calls.

**Parameters:**

- `cache_obj` — A cache object created by Cache()
- `url` — The URL whose cached response should be removed

**Returns:** Unit

**Examples:**

```ntnt
cache_delete(my_cache, "https://api.example.com/data")  // => ()  // Invalidate a cached URL
```

**Errors:**

- **TypeError**: Invalid cache object — *Fix: Pass a cache object created by Cache()*
- **TypeError**: Expected cache object — *Fix: First argument must be a Map with _cache_id*
- **TypeError**: cache.delete() requires URL string — *Fix: Pass a String URL as the second argument*

**See also:** `Cache`, `cache_fetch`, `cache_clear`

*Since v0.1.0*

---

#### `cache_fetch`

```ntnt
cache_fetch(cache_obj: Map, url_or_options: String | Map) -> Result<Response, String>
```

Fetch a URL using a cache, returning a cached response if available.

Checks the cache for a response matching the URL and redirect policy/hop limit. Redirect mode, aliases, hop limit and follow/error timeout are validated on cache hits. Secret-bearing request options are rejected because cache keys do not include credentials. Use fetch() directly for body_file uploads. Cache keys do not include file contents. On a cache miss, performs the HTTP request via fetch(), stores the successful response in the cache, and returns it. This is the internal function backing cache.fetch() method calls.

**Parameters:**

- `cache_obj` — A cache object created by Cache()
- `url_or_options` — A URL string or options Map (must include 'url' key)

**Returns:** Result<Response, String> with the HTTP response (from cache or network)

**Examples:**

```ntnt
cache_fetch(my_cache, "https://api.example.com/data")  // => Ok({status: 200, ...})  // Fetch with caching
```

**Errors:**

- **TypeError**: Invalid cache object — *Fix: Pass a cache object created by Cache()*
- **TypeError**: Expected cache object — *Fix: First argument must be a Map with _cache_id*
- **TypeError**: Options must include 'url' — *Fix: Include 'url' key in the options map*
- **TypeError**: cache.fetch() requires URL string or options map — *Fix: Pass a String URL or a Map with request options*

**See also:** `Cache`, `cache_delete`, `cache_clear`, `fetch`

*Since v0.1.0*

---

#### `download`

```ntnt
download(url_or_options: String | Map, file_path: String, file_options?: Map) -> Result<Map, String>
```

Stream an HTTP response to a file and promote it atomically.

A String performs the legacy GET behavior, including parent creation, overwrite, and preservation of Unix regular-file permissions when replacing a destination. A request Map accepts the same request fields and safety rules as fetch() except body_file. Its safe file defaults reject overwrite and missing parents. file_options can set overwrite and create_parent. Failed requests leave an existing destination unchanged. Both forms follow redirects by default with the same modes as fetch(). Follow/error streamed bytes are bounded by NTNT_MAX_RESPONSE_SIZE. HTTP status errors never echo response bodies. Explicit manual retains legacy transfer budgets and cancellation. Failures before promotion preserve the destination and remove the temporary file. Promotion is the commit point; committed no-overwrite cleanup failure returns Ok with cleanup_warning and temporary_path. sha256 is the lowercase hex SHA-256 of the bytes written, computed during transfer.

**Parameters:**

- `url_or_options` — A URL String for GET or a fetch-compatible request Map
- `file_path` — The local file path to save the downloaded content
- `file_options` — Optional Map with overwrite and create_parent Bool fields

**Returns:** Result<Map{status: Int, path: String, size: Int, bytes_written: Int, sha256: String, headers: Map}, String>

**Examples:**

```ntnt
download("https://example.com/file.zip", "./file.zip")  // => Ok({status: 200, path: "./file.zip", size: 1024, bytes_written: 1024, sha256: "...", ...})  // Legacy GET download
download(map { "url": "https://example.com/audio", "method": "POST", "json": map { "text": "Hello" } }, "./take.wav", map { "create_parent": true })  // => Ok({status: 200, path: "./take.wav", ...})  // Binary POST download
```

**Errors:**

- **TypeError**: download() requires a URL String or request Map — *Fix: Pass a URL String or fetch-compatible request Map*
- **RuntimeError**: Failed to create directory: ... — *Fix: Ensure the parent directory path is valid and writable*
- **RuntimeError**: Failed to create file: ... — *Fix: Ensure the file path is valid and writable*
- **RuntimeError**: HTTP error: status ... — *Fix: Check the URL and server availability*

**See also:** `fetch`

*Since v0.1.0*

---

#### `fetch`

```ntnt
fetch(url_or_options: String | Map, options?: Map) -> Result<Response, String>
```

Make an HTTP request to a URL.

Accepts one or two arguments: - One argument: a URL string for a simple GET request, or an options map   with full control over method, headers, body, authentication, cookies, and timeout. - Two arguments: a URL string and an options map. The URL is merged into   the options map automatically. Options map keys: url, method, headers, body, body_file, json, form, auth, cookies, timeout, redirect, follow_redirects, max_redirects. Redirect defaults to "follow". "manual" returns the actual response; "error" rejects 301/302/303/307/308 even without Location. follow_redirects:true/false aliases follow/manual; conflicting options fail before contact or cache lookup. max_redirects defaults to 5 (1..10). Follow validates and pins every protected hop without proxies. Follow/error reject URL userinfo, controls, and explicit Host. Follow also rejects HTTPS downgrades, cycles, and malformed/multiple/oversized Location; missing Location is terminal. Origins compare scheme, normalized hostname and effective port. Same-origin credentials (including Secret values) survive. Origin changes permanently strip auth/cookies and caller headers except non-Secret Accept, Accept-Language, User-Agent. Response cookies are never forwarded. Cross-origin body replay fails before contact. POST 301/302 and non-GET/HEAD 303 become GET, clearing bodies and entity headers. body_file takes a regular file path and streams its bytes with Content-Length. Relative paths resolve from the calling script. Keep the file unchanged until fetch returns. Omit body, json, form, Content-Length and Transfer-Encoding. A redirect that would resend the file fails even on the same origin. Follow/error use one timeout budget (default 30 seconds); zero expires before contact. Blocking system DNS and filesystem operations cannot be interrupted by this budget. Text honors Content-Type charset and BOM, replacing malformed sequences. Received bytes and decoded UTF-8 are each capped by NTNT_MAX_RESPONSE_SIZE (default 50 MiB). Explicit manual preserves legacy timeout/size behavior. HTTP 4xx/5xx remain Ok responses. Cycle identity includes normalized URL and method, allowing same-URL POST-to-GET redirects. Secret values are accepted in headers, cookies, basic-auth fields, raw bodies, JSON leaves, and form values. Every remaining Secret requires HTTPS on each hop; APP_ENV=development permits same-origin loopback HTTP redirects through the existing independent SSRF gate and direct connection. Removed values never return on A->B->A. A denied next request does not undo an earlier request that may have been processed.

**Parameters:**

- `url_or_options` — A URL string for GET, or a Map with request options
- `options` — (optional) A Map with request options when first argument is a URL string

**Returns:** Result<Response, String> where Response is a Map with status, status_text, headers, body, ok, url, redirected, and cookies fields

**Examples:**

```ntnt
fetch("https://api.example.com/data")  // => Ok({status: 200, body: "...", ...})  // Simple GET request
fetch("https://example.com/object", map { "method": "PUT", "body_file": "whole.bin" })  // Stream a binary file with its length
// POST with JSON body (1-arg form)
let opts = map {
  "url": "https://api.example.com",
  "method": "POST",
  "json": map { "key": "value" }
}
fetch(opts)
// => Ok({status: 201, ...})
// POST with JSON body (2-arg form)
fetch("https://api.example.com", map {
  "method": "POST",
  "json": map { "key": "value" }
})
// => Ok({status: 201, ...})
```

**Errors:**

- **TypeError**: fetch() requires a URL string or options map — *Fix: Pass a String URL or a Map with request options*
- **TypeError**: fetch() requires 'url' option — *Fix: Include 'url' key in the options map*
- **TypeError**: fetch() follow_redirects must be a Bool — *Fix: Pass true or false for follow_redirects*
- **TypeError**: fetch() redirect conflicts with follow_redirects — *Fix: Use one redirect option or matching aliases*
- **TypeError**: Secret-bearing HTTP requests require HTTPS — *Fix: Use HTTPS, or set APP_ENV=development for localhost/loopback HTTP*
- **RuntimeError**: Unsupported HTTP method — *Fix: Use GET, POST, PUT, DELETE, PATCH, or HEAD*

**See also:** `download`, `cache_fetch`

*Since v0.1.0*

---

#### `probe_fetch`

```ntnt
probe_fetch(options: Map) -> Result<Map, String>
```

Perform a fresh direct HTTP/1.1 GET monitoring sample; never follow redirects, use proxies/pools, retry addresses, or replay HTTP. Select only the first address from the existing SSRF-approved DNS set (a failed first address is terminal). Options: url, timeout_ms (default 30000; Int 1..60000), optional start_deadline_ms (UTC epoch ms) and start_monotonic_deadline_ms (std/time monotonic_now origin). Start authorization is checked after DNS/socket setup immediately before TCP connect, the first target contact (SYN), not the later HTTP write. Expiry returns exactly start_deadline_expired. This is userspace check-adjacent-syscall timing, not a guarantee about NIC wire time. Once contact is authorized, TLS and response may complete after the start deadline, subject to the independent timeout budget. sample_started_at_ms records the first connect attempt, sample_finished_at_ms the completed response; these UTC timestamps are not admission/queue timestamps. TLS verifies against host CA roots and the hostname, without bundled roots. SSL_CERT_FILE / SSL_CERT_DIR override host discovery. Trust is cached at first TLS use; restart NTNT after updates. Initial local OS/filesystem trust discovery is synchronous and cannot be interrupted by the network timeout budget. Existing HTTP SSRF policy applies; disabling SSRF protection rejects this probe API rather than bypassing validation. GET is the only method; redirect:manual/follow_redirects:false are optional. All other fetch options, credentials, headers, and Secret values are rejected. Timeout includes DNS, setup, connect, TLS and response. At most 16 complete probes run concurrently. Blocking system DNS can outlive caller waiting, but its worker cannot connect; at most 16 DNS workers run simultaneously, including timed-out workers. Probe or resolver saturation returns an error without target contact. Body bytes and decoded UTF-8 are capped by NTNT_MAX_RESPONSE_SIZE (default 50 MiB).

**Parameters:**

- `options` — Probe options Map

**Returns:** Result<Map, String> with status, body, headers and sample timestamps

**See also:** `fetch`

---

## std/http/server

HTTP response builders for server route handlers

```ntnt
import { sse, ws_endpoint, websocket } from "std/http/server"
```

### Functions

| Function | Description |
|----------|-------------|
| [`check_limit`](#check_limit) | Count one event against an app-defined rate-limit key in this process. |
| [`delete_cookie`](#delete_cookie) | Build a Set-Cookie header value that deletes a cookie. |
| [`error`](#error) | Create an HTTP 500 Internal Server Error response. |
| [`get_cookie`](#get_cookie) | Get a specific cookie value from a request. |
| [`get_cookies`](#get_cookies) | Get all cookies from a request as a map. |
| [`html`](#html) | Create an HTML HTTP response. |
| [`json`](#json) | Create a JSON HTTP response. |
| [`not_found`](#not_found) | Create an HTTP 404 Not Found response. |
| [`on_error`](#on_error) | Register a global error handler for HTTP route handlers. |
| [`on_not_found`](#on_not_found) | Serve your own page for an address that matches no route and no static file. |
| [`parse_form`](#parse_form) | Parse a request body (or raw string) as URL-encoded form data. |
| [`parse_json`](#parse_json) | Parse a request body (or raw string) as JSON. |
| [`parse_multipart`](#parse_multipart) | Parse a multipart/form-data request body. |
| [`redirect`](#redirect) | Create an HTTP 302 redirect response. |
| [`redirect_safe`](#redirect_safe) | Create a safe HTTP 302 redirect response that prevents open redirect attacks. |
| [`response`](#response) | Create a fully custom HTTP response. |
| [`save_upload`](#save_upload) | Save an uploaded file to disk. |
| [`send_file`](#send_file) | Stream a file from disk after the handler returns. The server opens the file only when sending the response and returns 404 if it is gone. |
| [`set_cookie`](#set_cookie) | Build a Set-Cookie header value string. |
| [`sse`](#sse) | Return a Server-Sent Events stream of a broadcast bus from a GET handler. |
| [`static_file`](#static_file) | Create a cacheable HTTP response for static assets. |
| [`status`](#status) | Create a plain-text HTTP response with an explicit status code. |
| [`text`](#text) | Create a plain-text HTTP response with status 200. |
| [`too_many_requests`](#too_many_requests) | Create a 429 Too Many Requests response. |
| [`websocket`](#websocket) | Accept a WebSocket from a GET handler. |
| [`with_cookie`](#with_cookie) | Add a Set-Cookie header to a response. |
| [`ws_close`](#ws_close) | Close a WebSocket after its queued messages are written. |
| [`ws_endpoint`](#ws_endpoint) | Register a WebSocket endpoint during application setup. |
| [`ws_send`](#ws_send) | Queue one message on a WebSocket connection. |

#### `check_limit`

```ntnt
check_limit(key: String, rate: String) -> Map
```

Count one event against an app-defined rate-limit key in this process.

For limits the server cannot see, such as per email address, account or form + client IP. Uses the same GCRA store design as the built-in limiter (process memory, up to NTNT_RATE_LIMIT_MAX_KEYS keys for each rate, with one shared store past 32 different rates; resets on restart, not shared across hosts) but works whether or not NTNT_RATE_LIMIT is on: calling it is the opt-in. Keys are hashed; the raw key is not retained. Shared across all HTTP worker interpreters in the process.

**Parameters:**

- `key` — Any string identifying what is limited, e.g. "contact-email:" + email.
- `rate` — "N/second", "N/minute", "N/hour" or "N/day".

**Returns:** map { allowed: Bool, limit: Int, remaining: Int, retry_after: Int, reset: Int } (seconds).

**Examples:**

```ntnt
check_limit("contact-email:" + email, "3/day")["allowed"]  // => true  // First submission today
check_limit("login:" + req.client_ip, "5/minute")["remaining"]  // => 4  // Budget left after the first attempt
```

**Errors:**

- **TypeError**: check_limit() requires a key string and a rate string — *Fix: Pass two strings*
- **RuntimeError**: invalid rate — *Fix: Use N/second|minute|hour|day, e.g. \"5/minute\"*

**See also:** `too_many_requests`

*Since v0.6.0*

---

#### `delete_cookie`

```ntnt
delete_cookie(name: String, options?: Map) -> String
```

Build a Set-Cookie header value that deletes a cookie.

Returns a Set-Cookie header string with Max-Age=0 to instruct the browser to delete the cookie. The options map can specify `path` and `domain` to ensure the correct cookie is deleted.

**Parameters:**

- `name` — The name of the cookie to delete.
- `options` — Optional map with `path` and `domain` to match the original cookie.

**Returns:** A Set-Cookie header value string that deletes the cookie.

**Examples:**

```ntnt
delete_cookie("session")  // => "session=; Path=/; Max-Age=0"  // Delete cookie
```

**Errors:**

- **TypeError**: delete_cookie() requires 1 or 2 arguments — *Fix: Pass cookie name and optional options*

**See also:** `set_cookie`, `with_cookie`

*Since v0.3.11*

---

#### `error`

```ntnt
error(message: String) -> Response
```

Create an HTTP 500 Internal Server Error response.

Returns a Response map with status 500, Content-Type `text/plain; charset=utf-8`, and the provided message as the body.

**Parameters:**

- `message` — The error message to send as the response body.

**Returns:** A Response map with status 500, text/plain content-type, and the error message body.

**Examples:**

```ntnt
error("Something went wrong")  // => Response { status: 500, body: "Something went wrong" }  // 500 error response
```

**Errors:**

- **TypeError**: error() requires a string — *Fix: Pass a String message as the argument*

**See also:** `not_found`, `status`, `text`, `html`, `json`, `response`

*Since v0.1.0*

---

#### `get_cookie`

```ntnt
get_cookie(req: Request, name: String) -> Option<String>
```

Get a specific cookie value from a request.

Parses the request's Cookie header and returns the value of the named cookie wrapped in Some, or None if the cookie is not present.

**Parameters:**

- `req` — The Request map containing headers.
- `name` — The name of the cookie to retrieve.

**Returns:** Some(value) if the cookie exists, None otherwise.

**Examples:**

```ntnt
get_cookie(req, "session")  // => Some("abc123")  // Get existing cookie
get_cookie(req, "missing")  // => None  // Cookie not found
```

**Errors:**

- **TypeError**: get_cookie() requires a request map and cookie name — *Fix: Pass a Request and String*

**See also:** `get_cookies`, `set_cookie`, `with_cookie`

*Since v0.3.11*

---

#### `get_cookies`

```ntnt
get_cookies(req: Request) -> Map<String, String>
```

Get all cookies from a request as a map.

Parses the request's Cookie header and returns all cookie name-value pairs as a Map. Returns an empty map if no cookies are present.

**Parameters:**

- `req` — The Request map containing headers.

**Returns:** A Map<String, String> of cookie names to values.

**Examples:**

```ntnt
get_cookies(req)  // => map { "session": "abc", "theme": "dark" }  // All cookies
```

**Errors:**

- **TypeError**: get_cookies() requires a request map — *Fix: Pass a Request map*

**See also:** `get_cookie`, `set_cookie`, `with_cookie`

*Since v0.3.11*

---

#### `html`

```ntnt
html(body: String, status_code?: Int) -> Response
```

Create an HTML HTTP response.

Returns a Response map with Content-Type `text/html; charset=utf-8`. Accepts an optional second argument to override the default 200 status code. Includes cache-control and pragma headers to prevent browser caching of dynamic HTML content.

**Parameters:**

- `body` — The HTML string to send as the response body.
- `status_code` — Optional HTTP status code (defaults to 200).

**Returns:** A Response map with the given status, text/html content-type, and no-cache headers.

**Examples:**

```ntnt
html("<h1>Hello</h1>")  // => Response { status: 200, body: "<h1>Hello</h1>" }  // HTML response
html("<h1>Not Found</h1>", 404)  // => Response { status: 404 }  // HTML with custom status
html("<h1>Hi</h1>", 200, map { "x-custom": "value" })  // HTML with custom headers
```

**Errors:**

- **TypeError**: html() requires 1 to 3 arguments (body, optional status_code, optional headers) — *Fix: Pass 1 to 3 arguments*
- **TypeError**: html() body must be a string — *Fix: Ensure the first argument is a String*
- **TypeError**: html() status code must be an integer — *Fix: Pass an Int as the second argument*
- **TypeError**: html() headers must be a map — *Fix: Pass a Map as the third argument*

**See also:** `text`, `json`, `status`, `redirect`, `response`

*Since v0.1.0*

---

#### `json`

```ntnt
json(data: Any, status_code?: Int) -> Response
```

Create a JSON HTTP response.

Serializes the given value (typically a Map or Array) to a JSON string and returns a Response with Content-Type `application/json`. Accepts an optional second argument to override the default 200 status code. Includes cache-control headers to prevent browser caching of API responses.

**Parameters:**

- `data` — The value to serialize as JSON (Map, Array, String, Int, Float, Bool, or Unit).
- `status_code` — Optional HTTP status code (defaults to 200).

**Returns:** A Response map with the given status, application/json content-type, and no-cache headers.

**Examples:**

```ntnt
json(map { "ok": true })  // => Response { status: 200, body: "{\"ok\":true}" }  // JSON response
json(map { "error": "not found" }, 404)  // => Response { status: 404 }  // JSON with custom status
```

**Errors:**

- **TypeError**: json() requires 1 or 2 arguments (data, optional status_code) — *Fix: Pass 1 or 2 arguments*
- **TypeError**: json() status code must be an integer — *Fix: Pass an Int as the second argument*

**See also:** `text`, `html`, `status`, `redirect`, `response`, `parse_json`

*Since v0.1.0*

---

#### `not_found`

```ntnt
not_found() -> Response
```

Create an HTTP 404 Not Found response.

Returns a Response map with status 404, Content-Type `text/plain; charset=utf-8`, and body "Not Found". Takes no arguments.

**Returns:** A Response map with status 404, text/plain content-type, and body "Not Found".

**Examples:**

```ntnt
not_found()  // => Response { status: 404, body: "Not Found" }  // 404 response
```

**See also:** `error`, `status`, `text`, `html`, `json`, `response`

*Since v0.1.0*

---

#### `on_error`

```ntnt
on_error(handler: fn(req: Request, error: String) -> Response) -> Unit
```

Register a global error handler for HTTP route handlers.

When a route handler throws an unhandled error, the registered callback is called with the request and error message instead of returning the default 500 error page. If the callback itself errors, falls back to the default error response.

**Parameters:**

- `handler` — A function that receives (request, error_message) and returns a Response.

**Returns:** Unit

**Examples:**

```ntnt
on_error(fn(req, err) { html(template("views/error.html", map { "message": "Something went wrong" })) })  // Custom error page (use templates to avoid XSS)
```

**Gotchas:**

- The handler is called on the interpreter thread; if it errors, the default error page is shown
- It does not run for an address that matches nothing. Use `on_not_found` for that page.

**See also:** `on_not_found`, `on_shutdown`

*Since v0.4.0*

---

#### `on_not_found`

```ntnt
on_not_found(handler: fn(req: Request) -> Response) -> Unit
```

Serve your own page for an address that matches no route and no static file.

The response is sent as the handler returns it, so set the 404 status yourself. A 404 that a route handler returns is left alone. Without a handler, or if it raises an error or returns something else, the server sends its built-in 404 page.

Middleware does not run first, so `req.context` is empty. The exception is a missing file in a `serve_static` folder with `"middleware": true`.

**Parameters:**

- `handler` — A function that receives the request and returns a Response.

**Returns:** Unit

**Examples:**

```ntnt
on_not_found(fn(req) { response(404, map { "content-type": "text/html; charset=utf-8" }, template("views/not-found.html", map { "path": req.path })) })  // Your own 404 page
```

**Gotchas:**

- `html()` sends status 200. Use `response(404, ...)` so search engines don't index the page. `template()` returns text, so wrap it in a response too.
- The handler runs for every unmatched request, including bots probing for other software. Keep it light. These requests count toward the rate limit, if you use it.

**See also:** `on_error`, `not_found`, `serve_static`

*Since v0.6.12*

---

#### `parse_form`

```ntnt
parse_form(req: Request | String) -> Map<String, String>
```

Parse a request body (or raw string) as URL-encoded form data.

Accepts either a Request map (extracts the `body` field) or a plain String. Splits the body on `&` and `=` to produce key-value pairs. Keys and values are URL-decoded automatically. Keys without a value are mapped to an empty string.

**Parameters:**

- `req` — A Request map with a `body` field, or a raw URL-encoded form string.

**Returns:** A Map<String, String> of decoded form field names to values.

**Examples:**

```ntnt
parse_form("name=Alice&age=30")  // => map { "name": "Alice", "age": "30" }  // Parse form data
parse_form("q=hello+world")  // => map { "q": "hello world" }  // URL-decoded values
```

**Errors:**

- **TypeError**: parse_form() requires a request with body — *Fix: Pass a Request map that contains a body field*
- **TypeError**: parse_form() requires a request map or body string — *Fix: Pass a Request map or a String*

**See also:** `parse_json`, `json`

*Since v0.1.0*

---

#### `parse_json`

```ntnt
parse_json(req: Request | String) -> Result<Map<String, Any>, String>
```

Parse a request body (or raw string) as JSON.

Accepts either a Request map (extracts the `body` field) or a plain String. Returns a Result enum: `Ok(value)` on success with the parsed data, or `Err(message)` if the JSON is malformed. JSON null values become None.

**Parameters:**

- `req` — A Request map with a `body` field, or a raw JSON string.

**Returns:** Result<Map<String, Any>, String> -- Ok with parsed value, or Err with parse error message.

**Examples:**

```ntnt
parse_json("{\"key\": \"value\"}")  // => Ok(map { "key": "value" })  // Parse JSON string
parse_json("not json")  // => Err("expected ...")  // Returns Err on invalid JSON
```

**Errors:**

- **TypeError**: parse_json() requires a request with body — *Fix: Pass a Request map that contains a body field*
- **TypeError**: parse_json() requires a request map or body string — *Fix: Pass a Request map or a String*

**Gotchas:**

- JSON null values are parsed as None (not Unit), matching std/json behavior

**See also:** `json`, `parse_form`

*Since v0.1.0*

---

#### `parse_multipart`

```ntnt
parse_multipart(req: Request) -> Result<Map<String, Any>, String>
```

Parse a multipart/form-data request body.

Extracts fields and files from a multipart request. Text fields are returned as String values. File fields are returned as Maps with: `filename` (String), `content_type` (String), `size` (Int), `data_bytes` (Array<Int>), and `data` (String - best-effort text compatibility field).

Buffered multipart/form-data requests populate `body_bytes` with the raw bytes. Other content types leave this array empty. With `body: "file"`, the entire multipart envelope goes to disk and is unavailable to this parser. Use `save_upload()` to write `data_bytes` directly to disk without UTF-8 loss.

**Parameters:**

- `req` — The Request map with Content-Type header and body/body_bytes.

**Returns:** Ok(Map) with field names as keys, or Err(String) on parse failure.

**Examples:**

```ntnt
let fields = parse_multipart(req)?
let name = fields["name"]
let file = fields["document"]
print("Uploaded: #{file[\"filename\"]}, #{file[\"size\"]} bytes")
```

**Errors:**

- **TypeError**: parse_multipart() requires a request map — *Fix: Pass a Request map*
- **ParseError**: Invalid multipart boundary — *Fix: Ensure Content-Type header includes boundary*

**See also:** `save_upload`, `parse_form`

*Since v0.3.11*

---

#### `redirect`

```ntnt
redirect(url: String) -> Response
```

Create an HTTP 302 redirect response.

Returns a Response map with status 302 and a `Location` header set to the provided URL. The body is empty.

WARNING: This function does NOT validate the URL. If user input flows into this function, attackers can redirect users to malicious sites (open redirect). Use `redirect_safe()` instead when the URL comes from user input.

**Parameters:**

- `url` — The URL to redirect the client to (absolute or relative path).

**Returns:** A Response map with status 302, a Location header, and an empty body.

**Examples:**

```ntnt
redirect("/dashboard")  // => Response { status: 302, headers: { "location": "/dashboard" } }  // Redirect response
```

**Errors:**

- **TypeError**: redirect() requires a URL string — *Fix: Pass a String URL as the argument*

**Gotchas:**

- Does not validate URLs - use redirect_safe() for user-provided URLs

**See also:** `redirect_safe`, `text`, `html`, `json`, `status`, `response`

*Since v0.1.0*

---

#### `redirect_safe`

```ntnt
redirect_safe(url: String, fallback?: String) -> Response
```

Create a safe HTTP 302 redirect response that prevents open redirect attacks.

Only allows redirects to relative paths (e.g., /dashboard, ./page, ../back). Rejects absolute URLs, protocol-relative URLs (//evil.com), and dangerous schemes (javascript:, data:, etc.). If the URL is unsafe, redirects to the fallback URL (default: "/").

Use this function instead of `redirect()` when the URL comes from user input (e.g., query parameters, form fields, database values).

**Parameters:**

- `url` — The URL to redirect to (must be a relative path for safety).
- `fallback` — Optional fallback URL if the provided URL is unsafe (default: "/").

**Returns:** A Response map with status 302, a Location header, and an empty body.

**Examples:**

```ntnt
redirect_safe("/dashboard")  // => Response { status: 302, headers: { "location": "/dashboard" } }  // Safe relative redirect
redirect_safe("https://evil.com")  // => Response { status: 302, headers: { "location": "/" } }  // Unsafe URL redirects to fallback
redirect_safe("//evil.com/path", "/home")  // => Response { status: 302, headers: { "location": "/home" } }  // Protocol-relative URL rejected
```

**Errors:**

- **TypeError**: redirect_safe() requires a URL string — *Fix: Pass a String URL as the first argument*

**See also:** `redirect`, `text`, `html`, `json`, `status`, `response`

*Since v0.3.11*

---

#### `response`

```ntnt
response(status: Int, headers: Map<String, String>, body: String) -> Response
```

Create a fully custom HTTP response.

Provides complete control over status code, headers, and body. Header keys are lowercased automatically. Use this when the convenience builders (text, html, json) do not offer enough flexibility.

**Parameters:**

- `status` — The HTTP status code.
- `headers` — A Map of header names to header values.
- `body` — The response body string.

**Returns:** A Response map with the given status, headers (lowercased keys), and body.

**Examples:**

```ntnt
response(200, map { "X-Custom": "value" }, "OK")  // => Response { status: 200 }  // Custom response
```

**Errors:**

- **TypeError**: response() status must be an integer — *Fix: Pass an Int as the first argument*
- **TypeError**: response() headers must be a map — *Fix: Pass a Map as the second argument*
- **TypeError**: response() body must be a string — *Fix: Pass a String as the third argument*

**See also:** `text`, `html`, `json`, `status`, `redirect`, `static_file`

*Since v0.1.0*

---

#### `save_upload`

```ntnt
save_upload(file_field: Map, path: String) -> Result<Int, String>
```

Save an uploaded file to disk.

Writes the file data from a parsed multipart field to the specified path. Returns the number of bytes written on success. Parent directories are created automatically if they don't exist.

Security: Paths are validated to prevent directory traversal attacks. Relative paths are resolved from the current working directory. Paths containing `..` are rejected for security.

**Parameters:**

- `file_field` — The file field Map from parse_multipart() with `data_bytes` (or legacy `data`).
- `path` — The filesystem path to save the file to (relative or absolute).

**Returns:** Ok(Int) bytes written, or Err(String) on failure.

**Examples:**

```ntnt
save_upload(fields["photo"], "uploads/photo.jpg")  // => Ok(1024)  // Save to relative path
```

**Errors:**

- **TypeError**: save_upload() requires a file map and path — *Fix: Pass a file field and String path*
- **SecurityError**: Path traversal not allowed — *Fix: Use a path without '..' components*

**See also:** `parse_multipart`

*Since v0.3.11*

---

#### `send_file`

```ntnt
send_file(path: String, options?: Map) -> Response
```

Stream a file from disk after the handler returns. The server opens the file only when sending the response and returns 404 if it is gone.

Supports HEAD and single GET byte ranges. On Unix, a weak ETag based on file identity and timestamps supports If-None-Match. Publish changes by atomic replacement to avoid missing rapid in-place edits. Last-Modified reports the file timestamp when available but cannot validate a handler’s choice of file. If-Range always falls back to the full file. The server never gzips the file and sends `X-Content-Type-Options: nosniff`. The default cache policy is `private, no-cache`. Setting `max_age` keeps the response private and allows caching for that many seconds. File errors use `private, no-store`.

**Parameters:**

- `path` — Absolute or script-relative path. Authorize access and choose the path on the server.
- `options` — Optional map with `content_type` (default `application/octet-stream`), `download_name` (RFC 6266 attachment filename) and `max_age` (non-negative integer seconds).

**Returns:** A file response with no file bytes in the handler.

**Examples:**

```ntnt
get("/archive", fn(req: Request) { return send_file("files/archive.zip") })  // => Unit  // Stream a ZIP file
send_file("reports/latest.pdf", map { "content_type": "application/pdf", "download_name": "Résumé.pdf", "max_age": 60 })  // => Response  // Download a named PDF
```

**Errors:**

- **TypeError**: send_file() max_age must be a non-negative Int — *Fix: Pass a number of seconds or omit max_age*
- **TypeError**: send_file() content_type must be a valid media type — *Fix: Pass a MIME type such as application/pdf*

**See also:** `serve_static`, `static_file`, `response`

*Since v0.6.8*

---

#### `set_cookie`

```ntnt
set_cookie(name: String, value: String, options?: Map) -> String
```

Build a Set-Cookie header value string.

Constructs a properly formatted Set-Cookie header value with the given name, value, and optional attributes. The returned string can be used as a header value directly or with the `with_cookie` helper.

Options map supports: - `path` (String): Cookie path scope (default: "/") - `domain` (String): Cookie domain scope - `max_age` (Int): Max age in seconds - `secure` (Bool): Only send over HTTPS - `http_only` (Bool): Not accessible via JavaScript - `same_site` (String): "Strict", "Lax", or "None" - `expires` (String): Expiration date (RFC 7231 format) - `partitioned` (Bool): CHIPS partitioned cookie

**Parameters:**

- `name` — The cookie name.
- `value` — The cookie value.
- `options` — Optional map of cookie attributes.

**Returns:** A Set-Cookie header value string.

**Examples:**

```ntnt
set_cookie("session", "abc123")  // => "session=abc123; Path=/"  // Basic cookie
set_cookie("token", "xyz", map { "http_only": true, "secure": true })  // => "token=xyz; Path=/; HttpOnly; Secure"  // Secure cookie
```

**Errors:**

- **TypeError**: set_cookie() requires 2 or 3 arguments — *Fix: Pass name, value, and optional options map*

**See also:** `get_cookie`, `get_cookies`, `delete_cookie`, `with_cookie`

*Since v0.3.11*

---

#### `sse`

```ntnt
sse(bus: Broadcast, options?: Map) -> Response
```

Return a Server-Sent Events stream of a broadcast bus from a GET handler.

Middleware, authentication, status and headers apply as for any response; the stream opens only if this is the final response. The worker is released immediately: the open connection holds no interpreter. Events published after the stream opens are delivered; there is no replay. A comment heartbeat keeps proxies from timing out. Slow clients that fall behind the bus capacity are disconnected and should reconnect and refetch state. Options: `heartbeat_ms` (1000-300000, default 15000), `retry_ms` (client reconnect delay hint), `max_lifetime_ms` (1000-86400000, no limit by default: the stream then ends, and the browser reconnects through the normal HTTP pipeline). HEAD and non-2xx responses never open a stream. The process stream limit is 1024 by default (503 beyond it); configure max_connections in listen's `realtime` map. Disconnect releases the permit.

**Parameters:**

- `bus` — A Broadcast from std/concurrent broadcast()
- `options` — Optional map with `heartbeat_ms`, `retry_ms` and `max_lifetime_ms`

**Returns:** A streaming response

**Examples:**

```ntnt
get("/events", fn(req) { sse(bus) })  // => Unit  // Stream a bus to browsers via EventSource
```

**See also:** `broadcast`, `publish`

*Since v0.6.0*

---

#### `static_file`

```ntnt
static_file(content: String, content_type: String, max_age?: Int) -> Response
```

Create a cacheable HTTP response for static assets.

Returns a Response map with status 200, the specified Content-Type, and a `Cache-Control: public, max-age=<seconds>` header. The optional `max_age` parameter controls how long browsers cache the asset (defaults to 3600 seconds / 1 hour).

**Parameters:**

- `content` — The file content as a string.
- `content_type` — The MIME type for the Content-Type header (e.g., "text/css", "image/png").
- `max_age` — Optional cache duration in seconds (defaults to 3600).

**Returns:** A Response map with status 200, the given content-type, and public cache-control headers.

**Examples:**

```ntnt
static_file(css, "text/css")  // => Response { status: 200 }  // Static CSS with default 1h cache
static_file(js, "application/javascript", 86400)  // => Response { status: 200 }  // Static JS with 24h cache
```

**Errors:**

- **TypeError**: static_file() requires 2-3 arguments (content, content_type, optional max_age) — *Fix: Pass 2 or 3 arguments*
- **TypeError**: static_file() content must be a string — *Fix: Ensure the first argument is a String*
- **TypeError**: static_file() content_type must be a string — *Fix: Ensure the second argument is a String*
- **TypeError**: static_file() max_age must be an integer — *Fix: Pass an Int as the third argument*

**See also:** `text`, `html`, `json`, `response`

*Since v0.1.0*

---

#### `status`

```ntnt
status(code: Int, body: String) -> Response
```

Create a plain-text HTTP response with an explicit status code.

Returns a Response map with the specified status code, Content-Type `text/plain; charset=utf-8`, and the provided body string.

**Parameters:**

- `code` — The HTTP status code (e.g., 201, 400, 503).
- `body` — The plain-text body string.

**Returns:** A Response map with the given status and text/plain content-type.

**Examples:**

```ntnt
status(201, "Created")  // => Response { status: 201, body: "Created" }  // Custom status response
```

**Errors:**

- **TypeError**: status() requires int and string — *Fix: Pass an Int status code and a String body*

**See also:** `text`, `html`, `json`, `redirect`, `error`, `response`

*Since v0.1.0*

---

#### `text`

```ntnt
text(body: String) -> Response
```

Create a plain-text HTTP response with status 200.

Wraps the given string in a Response map with Content-Type set to `text/plain; charset=utf-8` and cache-control headers that prevent browser caching of dynamic content.

**Parameters:**

- `body` — The plain-text string to send as the response body.

**Returns:** A Response map with status 200, text/plain content-type, and no-cache headers.

**Examples:**

```ntnt
text("Hello, World!")  // => Response { status: 200, body: "Hello, World!" }  // Plain text response
```

**Errors:**

- **TypeError**: text() requires a string — *Fix: Pass a String value as the argument*

**See also:** `html`, `json`, `status`, `redirect`, `response`

*Since v0.1.0*

---

#### `too_many_requests`

```ntnt
too_many_requests(result?: Map) -> Response
```

Create a 429 Too Many Requests response.

Pass the map returned by `check_limit` to set `Retry-After` and the `RateLimit-Limit/Remaining/Reset` headers; without it `Retry-After` is 60.

**Parameters:**

- `result` — Optional check_limit result.

**Returns:** A 429 text/plain Response with Retry-After and no-store.

**Examples:**

```ntnt
too_many_requests(check_limit("k", "1/minute"))  // => Response { status: 429 }  // Return 429 with Retry-After
too_many_requests()  // => Response { status: 429, headers: { "retry-after": "60" } }  // Without a result, Retry-After is 60
```

**Errors:**

- **TypeError**: too_many_requests() takes an optional check_limit result map — *Fix: Pass the map from check_limit, or nothing*

**See also:** `check_limit`, `status`

*Since v0.6.0*

---

#### `websocket`

```ntnt
websocket(endpoint: WebSocketEndpoint, options?: Map) -> Response
```

Accept a WebSocket from a GET handler.

Middleware and your own authorization run first; the connection is upgraded only if this is the final, successful response. Denials and redirects are sent as ordinary HTTP. `state` is the connection's initial state: JSON data only (no functions, handles or secrets), at most 16 KiB. It is passed to each callback and replaced by its return value. `source` forwards a broadcast: each `publish()` after the upgrade is sent as one text message holding the published JSON value (SSE `event`/`id` are not added). JSON above the connection's message limit (`max_event_bytes`, capped at 256 KiB) closes that socket with 1009; publication and other subscribers are unaffected. A connection that falls behind the bus capacity is closed with 1013; reconnect and refetch state. The source subscription is released before the close handshake and `on_close`. Use `ntnt run` for upgrades; the buffered `ntnt test` harness returns 501.

**Parameters:**

- `endpoint` — A WebSocketEndpoint from ws_endpoint()
- `options` — Optional map with `state` and `source` (a Broadcast)

**Returns:** An upgrade response

**Examples:**

```ntnt
get("/ws", fn(req) { websocket(echo, map { "state": map { "count": 0 } }) })  // => Unit  // Accept a WebSocket
websocket(chat, map { "state": map { "user": user["id"] } })  // => Response  // Store the authenticated user's ID in state
websocket(live, map { "source": feed })  // => Response  // Forward a broadcast to the socket
```

**Errors:**

- **TypeError**: websocket() source must be a Broadcast from broadcast() — *Fix: Pass the value returned by broadcast()*
- **TypeError**: websocket() requires an endpoint from ws_endpoint() as its first argument — *Fix: Pass the value returned by ws_endpoint()*
- **TypeError**: WebSocket state must be JSON data — *Fix: Store only Maps, Arrays, Strings, numbers, Bools or None*
- **TypeError**: WebSocket state is N bytes; the limit is 16384 — *Fix: Keep state small; store IDs and look records up in callbacks*

**See also:** `ws_endpoint`, `ws_send`, `ws_close`

*Since v0.6.1*

---

#### `with_cookie`

```ntnt
with_cookie(response: Response, name: String, value: String, options?: Map) -> Response
```

Add a Set-Cookie header to a response.

Returns a new Response with the Set-Cookie header added. If the response already has Set-Cookie headers, the new cookie is appended (using an array for multiple Set-Cookie headers). This is the ergonomic way to set cookies without manually building headers.

**Parameters:**

- `response` — The Response map to add the cookie to.
- `name` — The cookie name.
- `value` — The cookie value.
- `options` — Optional map of cookie attributes (same as set_cookie).

**Returns:** A new Response map with the Set-Cookie header added.

**Examples:**

```ntnt
with_cookie(json(data), "session", "abc123")  // Add cookie to JSON response
with_cookie(html(page), "theme", "dark", map { "max_age": 86400 })  // Cookie with options
```

**Errors:**

- **TypeError**: with_cookie() requires 3 or 4 arguments — *Fix: Pass response, name, value, and optional options*

**See also:** `set_cookie`, `delete_cookie`, `get_cookie`

*Since v0.3.11*

---

#### `ws_close`

```ntnt
ws_close(conn: WebSocket, code?: Int, reason?: String) -> Result<Unit, String>
```

Close a WebSocket after its queued messages are written.

`code` is 1000 (default) or an application code from 3000 to 4999; `reason` is at most 123 bytes. Calling it again, or after the connection has closed, is harmless.

**Parameters:**

- `conn` — The connection passed to a callback
- `code` — Optional close code
- `reason` — Optional close reason

**Returns:** Ok(()) if the connection was open, Err otherwise

**Examples:**

```ntnt
ws_close(conn, 4000, "done")  // => Ok(())  // Close with an application code
ws_close(conn)  // => Ok(())  // Normal close (1000)
```

**Errors:**

- **TypeError**: ws_close() code must be 1000 or an application code from 3000 to 4999 — *Fix: Use 1000 or a code from 3000 to 4999*
- **TypeError**: ws_close() reason must be at most 123 bytes — *Fix: Shorten the reason*

**See also:** `ws_endpoint`, `ws_send`

*Since v0.6.1*

---

#### `ws_endpoint`

```ntnt
ws_endpoint(name: String, on_message: Function, options?: Map) -> WebSocketEndpoint
```

Register a WebSocket endpoint during application setup.

Call it at the top level of your app, like a route; calling it while the server is serving is an error. `on_message(conn, message, state)` runs on an HTTP worker for each message, one at a time per connection, and returns the next state (a plain value or `Ok(state)`; `Err` or a runtime error closes the connection with 1011). `message` is `map { "kind": "text"|"binary", "data": String|Array<Int> }`. Options: `on_open(conn, state) -> state`, `on_close(state, info)` (best effort after the socket is gone; info has `code` and `reason`; skipped if an earlier callback is still running or after a development reload), `origins` (exact allowed Origins), `allow_missing_origin` (for non-browser clients), `callback_timeout_ms` (100-300000, default 30000, counted from when a callback is next on its connection, including any wait for a free worker: past it the connection closes with 1011; a callback already running is not interrupted), `max_lifetime_ms` (1000-86400000, default 300000: the connection then closes with 1001 and the client reconnects through the normal HTTP pipeline; never unlimited). In development, a successful hot reload (main file, route file, middleware or lib) closes open connections with 1012; callbacks still queued for them and their `on_close` are not run on the reloaded code. With several development workers only worker 0 reloads: until the server restarts, the others run no callbacks and close the sockets they accept with 1012. Without `origins`, the origin of `SITE_URL` is allowed; in development, localhost origins are allowed; in production with neither, registration fails. Request Host headers are never trusted.

**Parameters:**

- `name` — Stable endpoint name (letters, digits, `_`, `-`, `.`)
- `on_message` — Function(conn, message, state) returning the next state
- `options` — Optional map: on_open, on_close, origins, allow_missing_origin, callback_timeout_ms, max_lifetime_ms

**Returns:** A WebSocketEndpoint for websocket()

**Examples:**

```ntnt
let echo = ws_endpoint("echo", fn(conn, message, state) { ws_send(conn, message["data"]); state })  // => WebSocketEndpoint  // Echo every message
let chat = ws_endpoint("chat", on_message, map { "origins": ["https://app.example.com"], "on_open": on_open })  // => WebSocketEndpoint  // Explicit trusted origin and an open hook
```

**Errors:**

- **RuntimeError**: ws_endpoint() can only be called during application setup, before the server starts serving — *Fix: Call ws_endpoint at the top level of the app, before listen()*
- **RuntimeError**: ws_endpoint needs trusted origins in production: set SITE_URL or pass the `origins` option — *Fix: Set SITE_URL or pass the origins option*
- **TypeError**: ws_endpoint() name must be 1-64 characters of letters, digits, '_', '-' or '.' — *Fix: Use a short stable name such as chat*
- **TypeError**: unknown ws_endpoint() option — *Fix: Use on_open, on_close, origins, allow_missing_origin, callback_timeout_ms or max_lifetime_ms*

**See also:** `websocket`, `ws_send`, `ws_close`

*Since v0.6.1*

---

#### `ws_send`

```ntnt
ws_send(conn: WebSocket, data: String | Array<Int>) -> Result<Unit, String>
```

Queue one message on a WebSocket connection.

A String is sent as text; an Array of Ints from 0 to 255 as binary. `Ok` means the message was queued, not that the client received it. Each connection queues at most 16 messages / 256 KiB; beyond that, or after the connection closes, the result is `Err`. Never waits for the socket.

**Parameters:**

- `conn` — The connection passed to a callback
- `data` — A String (text) or Array of 0-255 Ints (binary)

**Returns:** Ok(()) when queued, Err(reason) otherwise

**Examples:**

```ntnt
ws_send(conn, "hello")  // => Ok(())  // Send a text message
ws_send(conn, [0, 1, 255])  // => Ok(())  // Send a binary message
```

**Errors:**

- **TypeError**: ws_send() data must be a String (text) or Array of 0-255 Ints (binary) — *Fix: Convert the value with str() (or JSON-encode it) or send bytes as Ints from 0 to 255*
- **TypeError**: ws_send() requires a WebSocket connection as its first argument — *Fix: Pass the conn argument your callback received*

**See also:** `ws_endpoint`, `ws_close`

*Since v0.6.1*

---

## std/jobs

Background job queue with persistent storage

```ntnt
import { configure_queue, enqueue, resolve_job } from "std/jobs"
```

### Functions

| Function | Description |
|----------|-------------|
| [`assert_enqueued`](#assert_enqueued) | Assert that a job was enqueued in testing mode. |
| [`assert_not_enqueued`](#assert_not_enqueued) | Assert that a job was NOT enqueued in testing mode. |
| [`batch`](#batch) | Create a new job batch that buffers enqueues until sealed. |
| [`batch_id`](#batch_id) | Returns the batch ID of the currently-executing job, or None. |
| [`batch_status`](#batch_status) | Get the current status and counters for a batch. |
| [`cancel_job`](#cancel_job) | Cancel a job by its ID. |
| [`clear_jobs`](#clear_jobs) | Clear all jobs from the test queue without executing them. |
| [`configure_queue`](#configure_queue) | Configure job storage and terminal-history TTLs for this process. Breaking in 0.6.11: drain and back up older queues on their original runtime. Select a fresh store for all producers, workers and tools. An unmarked, populated jobs: namespace is rejected, not migrated. Default store: "sqlite:./jobs.db". Completed/cancelled records expire 30 days after finishing; dead/failed/expired/resolved_non_success after 90 days. Optional retention map: enabled (boolean), completed_days, failed_days and resolution_days. Resolution receipts expire independently after 90 days by default even when ordinary retention is disabled. Day counts must be integers 1..365000. Omitting retention uses defaults. Use the same configuration in every writer. Settings affect subsequent state writes, not existing TTLs or legacy history without TTL. Live jobs have no TTL. Redis expires keys natively; SQLite physically sweeps expired KV rows in bounded batches while the store is open. No count/byte eviction limits. Durable execution leases default to 300 seconds, renewed every 30 seconds. Advanced lease_seconds accepts integers 10..86400; renewal uses one-third of the duration capped at 30 seconds. Configure before starting workers. A worker sharing the Redis/Valkey producer connection can try a temporary connection for renewal during perform or on_failure. This does not change the lease policy or retry the producer command. Redis/Valkey only: optional limits in integer milliseconds (1..4294967295). connect_timeout_ms covers trust, DNS, addresses, TCP, TLS and protocol setup per open or reconnect. Private worker opens can give up sooner. operation_timeout_ms caps one queue command or pipeline through its last reply. idle_timeout_ms limits gaps in Redis protocol progress during it. Neither extends internal guards nor limits lease renewal or job runtime. A timed-out write may have committed; inspect before retrying. Omission keeps existing waits. Repeat the same settings for the selected URL. Job CLI commands and ntnt worker require a persistent store. Testing mode cannot recover a failed persistent selection for those commands. On worker reload, the final store string, timeout settings, lease, retention and testing mode must match the setup selected at startup or scale-up. A mismatch fails initialization without reconfiguring the host. Expired unstarted claims recover automatically; authorized executions become outcome_unknown with no TTL or automatic replay. A positive job timeout is checked after perform returns, not an interrupt. Reaching it also leaves the attempt unknown, without on_failure. Interrupted public Redis/Valkey operations can also block retries (see job_reconciliation). A concurrency slot lasts as long as its lease, so a crashed worker's slot frees when that lease expires. Upgrade workers together; old active or claimed jobs without leases are shown as outcome_unknown. Keep queue changes out of top-level setup: worker, job CLI and hot reload replay reject pause_queue, resume_queue, cancel_job, retry_job, resolve_job and delete_jobs. Use a configuration-only file for inspection, not a script with side effects. A Redis/Valkey store uses the std/kv open() URL rules: redis:// and valkey:// are plaintext; rediss:// and valkeys:// use TLS verified against the host CA store (chain and host name), with no plaintext fallback. |
| [`delete_jobs`](#delete_jobs) | Clear only completed, cancelled, dead, expired or resolved_non_success job history. Legacy failed jobs can still run. Legacy cancellations carrying evidence of execution are skipped. Age is measured from creation; records without a valid creation time are skipped when filtering by age. Each removal checks that the record is unchanged and unleased. A storage error can leave earlier deletions committed. Uniqueness windows are independent of history. |
| [`drain_jobs`](#drain_jobs) | Execute all enqueued test jobs synchronously and return the count. |
| [`enqueue`](#enqueue) | Enqueue a background job for processing, or buffer a job into an open batch. |
| [`enqueue_at`](#enqueue_at) | Enqueue a job to run at a specific future time. |
| [`enqueue_batch`](#enqueue_batch) | Enqueue multiple jobs of the same type in one call. |
| [`enqueue_in`](#enqueue_in) | Enqueue a job to run after a delay in seconds. |
| [`enqueue_into`](#enqueue_into) | Dynamically add a job to a sealed batch. |
| [`job_reconciliation`](#job_reconciliation) | Inspect one page of unresolved jobs or a single unresolved attempt. |
| [`job_resolution`](#job_resolution) | Read the retained decision for one resolved job, independently of job history. |
| [`job_status`](#job_status) | Get the current status and data for a job by its ID. |
| [`jobs_status`](#jobs_status) | Read aggregate status of the shared job store, not worker-process counters. |
| [`list_jobs`](#list_jobs) | List jobs with optional status and queue filters. |
| [`pause_queue`](#pause_queue) | Pause a queue before new executions. Already authorized jobs can finish. Due jobs can still age-expire while paused, without running their bodies. |
| [`queue_status`](#queue_status) | Get the current status of a queue, including whether it is paused. |
| [`resolve_job`](#resolve_job) | Record a verified outcome for one unchanged uncertain attempt. Never replay it. |
| [`resume_queue`](#resume_queue) | Resume a queue — its jobs are eligible at the next matching poll. |
| [`retry_job`](#retry_job) | Re-queue a failed or dead job for another attempt. |
| [`scale_workers`](#scale_workers) | Scale the number of worker threads for a named band up or down. |
| [`seal`](#seal) | Publish a tracked batch and its distinct members together. |
| [`work_async`](#work_async) | Start one or more background worker threads that process jobs from the queue. |
| [`work_jobs`](#work_jobs) | Run a blocking worker loop that processes jobs from the queue. |
| [`worker_status`](#worker_status) | Return a status snapshot of the job worker system. |

#### `assert_enqueued`

```ntnt
assert_enqueued(job_name: String, args?: Map) -> Result<Bool, String>
```

Assert that a job was enqueued in testing mode.

Checks the test queue for a job with the given name. If args is provided, performs a partial match — every key in args must match the corresponding key in the job's payload. Returns Ok(true) on success, Err with a descriptive message listing what was actually enqueued on failure. Must call configure_queue(map { "mode": "testing" }) first.

**Parameters:**

- `job_name` — The job name to look for (e.g., "SendEmail")
- `args` — Optional map of payload keys to match (partial match)

**Returns:** Ok(true) if found and matches, Err with details otherwise

**Examples:**

```ntnt
assert_enqueued("SendEmail")  // Assert any SendEmail was enqueued
assert_enqueued("SendEmail", map { "to": "alice@example.com" })  // Assert SendEmail with specific args
```

**See also:** `assert_not_enqueued`, `drain_jobs`, `clear_jobs`

---

#### `assert_not_enqueued`

```ntnt
assert_not_enqueued(job_name: String) -> Result<Bool, String>
```

Assert that a job was NOT enqueued in testing mode.

Checks the test queue and returns an error if any job with the given name is found. Returns Ok(true) if no such job was enqueued. Must call configure_queue(map { "mode": "testing" }) first.

**Parameters:**

- `job_name` — The job name to check (e.g., "SendEmail")

**Returns:** Ok(true) if not enqueued, Err with details if found

**Examples:**

```ntnt
assert_not_enqueued("SendEmail")  // Assert no SendEmail was enqueued
```

**See also:** `assert_enqueued`, `drain_jobs`, `clear_jobs`

---

#### `batch`

```ntnt
batch(name: String, opts?: Map) -> Map
```

Create a new job batch that buffers enqueues until sealed.

Returns a batch handle (Map with _batch_id field). Jobs enqueued via enqueue(handle, job_name, args) are buffered in memory until seal() is called. Batches are not durable until sealed — a process crash loses buffered jobs.

**Parameters:**

- `name` — Human-readable name for the batch (for observability)
- `opts` — Optional map with "on_success", "on_complete", "on_death" callback functions

**Returns:** Batch handle map with _batch_id field

**Examples:**

```ntnt
batch("csv-import")  // Buffer an import
batch("daily-report")  // Create batch without callbacks
```

**Gotchas:**

- Callback options are accepted but do not invoke application code. Internal callback records are not proof that an application handler ran.

**See also:** `seal`, `batch_status`, `enqueue`

---

#### `batch_id`

```ntnt
batch_id() -> Option<String>
```

Returns the batch ID of the currently-executing job, or None.

Available inside a job's perform block when the job belongs to a batch. Use this to dynamically add more jobs to the same batch from within a job. Returns None for jobs not associated with a batch. Uses thread-local context set by the worker loop. Returns None when called outside a batch job.

**Returns:** Option<String> — Some(batch_id) or None

**Examples:**

```ntnt
let bid = batch_id()  // Get current job's batch ID
```

**See also:** `batch`, `enqueue`, `enqueue_into`

---

#### `batch_status`

```ntnt
batch_status(batch_id_or_handle: Any) -> Result<Map, String>
```

Get the current status and counters for a batch.

Accepts either a batch ID string or a batch handle map (with _batch_id field). After seal, new batches return one committed summary. Expired members count toward completion, not success. Unknown execution stays pending until resolved. A confirmed non-success increments resolved_non_success, not dead or cancelled. Unsettled summaries do not expire; completed summaries expire after 24 hours.

**Parameters:**

- `batch_id_or_handle` — Batch ID string or batch handle map

**Returns:** Result containing the batch metadata map or an error

**Examples:**

```ntnt
batch_status(b)  // Get status of a sealed batch via handle
batch_status("batch-abc-123")  // Get status by batch ID string
```

**See also:** `batch`, `seal`

---

#### `cancel_job`

```ntnt
cancel_job(job_id: String, opts?: Map) -> Result<Bool, String>
```

Cancel a job by its ID.

Cancel pending, scheduled, retrying, legacy failed or still-owned claimed work. For active work, force removes the matching lease and records outcome_unknown. It cannot undo an external effect. The job keeps its uniqueness window, has no history TTL and does not settle its batch. A missing lease on claimed or active work also means outcome_unknown; even force cannot cancel an unknown outcome.

**Parameters:**

- `job_id` — The job ID returned by enqueue()
- `opts` — Optional map. Pass `map { "force": true }` to fence active work.

**Returns:** Ok(true) if cancelled or fenced, Ok(false) otherwise. Check job_status after force: true does not mean terminal cancellation.

**Examples:**

```ntnt
cancel_job("abc-123")  // Cancel a pending job
cancel_job("abc-123", map { "force": true })  // Fence an active job for reconciliation
```

**See also:** `retry_job`, `job_status`

---

#### `clear_jobs`

```ntnt
clear_jobs() -> Result<Unit, String>
```

Clear all jobs from the test queue without executing them.

Empties the test queue. Useful for resetting state between tests. Must call configure_queue(map { "mode": "testing" }) first.

**Returns:** Ok(Unit) on success, Err if not in testing mode

**Examples:**

```ntnt
clear_jobs()  // Clear all enqueued test jobs
```

**See also:** `assert_enqueued`, `drain_jobs`

---

#### `configure_queue`

```ntnt
configure_queue(opts: Map) -> Result<Unit, String>
```

Configure job storage and terminal-history TTLs for this process. Breaking in 0.6.11: drain and back up older queues on their original runtime. Select a fresh store for all producers, workers and tools. An unmarked, populated jobs: namespace is rejected, not migrated. Default store: "sqlite:./jobs.db". Completed/cancelled records expire 30 days after finishing; dead/failed/expired/resolved_non_success after 90 days. Optional retention map: enabled (boolean), completed_days, failed_days and resolution_days. Resolution receipts expire independently after 90 days by default even when ordinary retention is disabled. Day counts must be integers 1..365000. Omitting retention uses defaults. Use the same configuration in every writer. Settings affect subsequent state writes, not existing TTLs or legacy history without TTL. Live jobs have no TTL. Redis expires keys natively; SQLite physically sweeps expired KV rows in bounded batches while the store is open. No count/byte eviction limits. Durable execution leases default to 300 seconds, renewed every 30 seconds. Advanced lease_seconds accepts integers 10..86400; renewal uses one-third of the duration capped at 30 seconds. Configure before starting workers. A worker sharing the Redis/Valkey producer connection can try a temporary connection for renewal during perform or on_failure. This does not change the lease policy or retry the producer command. Redis/Valkey only: optional limits in integer milliseconds (1..4294967295). connect_timeout_ms covers trust, DNS, addresses, TCP, TLS and protocol setup per open or reconnect. Private worker opens can give up sooner. operation_timeout_ms caps one queue command or pipeline through its last reply. idle_timeout_ms limits gaps in Redis protocol progress during it. Neither extends internal guards nor limits lease renewal or job runtime. A timed-out write may have committed; inspect before retrying. Omission keeps existing waits. Repeat the same settings for the selected URL. Job CLI commands and ntnt worker require a persistent store. Testing mode cannot recover a failed persistent selection for those commands. On worker reload, the final store string, timeout settings, lease, retention and testing mode must match the setup selected at startup or scale-up. A mismatch fails initialization without reconfiguring the host. Expired unstarted claims recover automatically; authorized executions become outcome_unknown with no TTL or automatic replay. A positive job timeout is checked after perform returns, not an interrupt. Reaching it also leaves the attempt unknown, without on_failure. Interrupted public Redis/Valkey operations can also block retries (see job_reconciliation). A concurrency slot lasts as long as its lease, so a crashed worker's slot frees when that lease expires. Upgrade workers together; old active or claimed jobs without leases are shown as outcome_unknown. Keep queue changes out of top-level setup: worker, job CLI and hot reload replay reject pause_queue, resume_queue, cancel_job, retry_job, resolve_job and delete_jobs. Use a configuration-only file for inspection, not a script with side effects. A Redis/Valkey store uses the std/kv open() URL rules: redis:// and valkey:// are plaintext; rediss:// and valkeys:// use TLS verified against the host CA store (chain and host name), with no plaintext fallback.

**Parameters:**

- `opts` — Map with optional store, connect_timeout_ms, idle_timeout_ms, operation_timeout_ms, retention, lease_seconds and testing-mode options

**Returns:** Result indicating success or error

**Examples:**

```ntnt
configure_queue(map { "store": "sqlite:./jobs.db" })  // Use SQLite for job storage
configure_queue(map { "store": "redis://localhost:6379" })  // Use Redis for job storage
configure_queue(map { "store": "rediss://cache.example.com:6380" })  // Use Redis over verified TLS
```

---

#### `delete_jobs`

```ntnt
delete_jobs(opts: Map) -> Result<Int, String>
```

Clear only completed, cancelled, dead, expired or resolved_non_success job history. Legacy failed jobs can still run. Legacy cancellations carrying evidence of execution are skipped. Age is measured from creation; records without a valid creation time are skipped when filtering by age. Each removal checks that the record is unchanged and unleased. A storage error can leave earlier deletions committed. Uniqueness windows are independent of history.

**Parameters:**

- `opts` — Map with required "status" and optional nonnegative Int "older_than_secs"

**Returns:** Ok(Int) with the actual deletion count, or Err for an invalid filter

**Examples:**

```ntnt
delete_jobs(map { "status": "completed" })  // Delete all completed jobs
delete_jobs(map { "status": "dead", "older_than_secs": 604800 })  // Delete dead jobs older than 7 days
```

**See also:** `list_jobs`, `clear_jobs`

---

#### `drain_jobs`

```ntnt
drain_jobs() -> Result<Int, String>
```

Execute all enqueued test jobs synchronously and return the count.

Takes all jobs from the test queue and executes each via the job's perform block synchronously in the current thread. Returns the number of jobs executed. Useful for integration tests that need to verify side effects. Must call configure_queue(map { "mode": "testing" }) first.

**Returns:** Ok(Int) with count of jobs executed, or Err on failure

**Examples:**

```ntnt
drain_jobs()  // Execute all pending test jobs
```

**See also:** `assert_enqueued`, `clear_jobs`

---

#### `enqueue`

```ntnt
enqueue(job_name: String, args: Map) -> Result<String, String>
enqueue(batch_handle: Map, job_name: String, args: Map) -> Result<Unit, String>
```

Enqueue a background job for processing, or buffer a job into an open batch.

Two-arg form on persistent queues: commit the job, ready entry and optional uniqueness reservation together. A duplicate returns the original ID without extending its window, even after completed history expires. Use positive integer seconds for unique. The payload holds JSON data: Some(x) and Ok(x) arrive as x. Jobs reject Err, functions and opaque values such as TCP sockets. Do not pass a KV handle: the queue can store its map fields, including the store URL. On unconfirmed admission inspect the job and its effects before retrying. A persistent parent failing after an unconfirmed publication preserves the candidate ID for job_reconciliation instead of automatically retrying. Testing mode captures each call with a fresh ID and no uniqueness reservation. Three-arg form buffers up to 256 JSON maps (1 MiB of JSON in total) in memory, returning Ok(Unit), not a job ID. Seal also checks the size of the encoded records before publishing anything.

**Parameters:**

- `job_name` — The registered job name (e.g., "SendEmail") — 2-arg form
- `args` — A map of arguments to pass to the job's perform block
- `batch_handle` — The batch handle returned by batch() — 3-arg form (first positional)

**Returns:** 2-arg: Result<String, String> containing the job ID; 3-arg: Result<Unit, String>

**Examples:**

```ntnt
enqueue("SendEmail", map { "to": "alice@example.com" })  // Enqueue an email job
enqueue(b, "ProcessRow", map { "row_id": row_id })  // Buffer job into a batch
```

**Gotchas:**

- The typechecker cannot distinguish the 2-arg and 3-arg overloads at compile time. Passing enqueue("name", string, map) will typecheck but fail at runtime. This is a known gap — the runtime validates argument types strictly.

---

#### `enqueue_at`

```ntnt
enqueue_at(job_name: String, timestamp: Int, args: Map) -> Result<String, String>
```

Enqueue a job to run at a specific future time.

The timestamp is a Unix nanosecond timestamp (Int). The job will not be picked up by workers until the current time reaches that timestamp.

**Parameters:**

- `job_name` — The registered job name (e.g., "SendEmail")
- `timestamp` — Unix nanosecond timestamp when the job should run
- `args` — A map of arguments to pass to the job's perform block

**Returns:** Result containing the job ID string or an error

**Examples:**

```ntnt
enqueue_at("SendEmail", now_nanos + 3600_000_000_000, map { "to": "alice@example.com" })  // Enqueue email in 1 hour
```

**See also:** `enqueue_in`, `enqueue`

---

#### `enqueue_batch`

```ntnt
enqueue_batch(job_name: String, args: Array<Map>) -> Result<Array<String>, String>
```

Enqueue multiple jobs of the same type in one call.

Checks all argument maps, including their stored nesting depth, before publishing or capturing any item. The outer argument map counts as one level. The limit is 126 levels on SQLite, 125 on Redis/Valkey and 127 in testing mode. A map whose first sorted key is `$serde_json::private::RawValue` is refused because the JSON reader would reinterpret it. A bad payload is reported by its zero-based index. Returns one ID per item. In persistent queues, a repeated unique item returns the prior ID while its window is live. Testing mode captures every item with a fresh ID. A later failure cannot roll back earlier children. A failing persistent parent that created a prefix records child_admission_partial rather than retrying. Inspect the failed item and earlier IDs with job_reconciliation.

**Parameters:**

- `job_name` — The registered job name (e.g., "SendEmail")
- `args` — Array of payload maps — one job created per element

**Returns:** Result containing array of job IDs, or error

**Examples:**

```ntnt
enqueue_batch("SendEmail", [map { "to": "alice@test.com" }, map { "to": "bob@test.com" }])  // Enqueue 2 email jobs
enqueue_batch("ProcessOrder", [])  // Empty array returns Ok([])
```

**Errors:**

- **TypeError**: enqueue_batch() args[N] must be a map — *Fix: Ensure every array element is a map*
- **RuntimeError**: Job 'X' is not registered — *Fix: Define the job with: job X on queue { perform(...) { ... } }*

**See also:** `enqueue`, `enqueue_at`, `enqueue_in`

---

#### `enqueue_in`

```ntnt
enqueue_in(job_name: String, delay_secs: Int, args: Map) -> Result<String, String>
```

Enqueue a job to run after a delay in seconds.

Calculates the future timestamp as `now + delay_secs` and enqueues the job to run no earlier than that time. Convenience wrapper around enqueue_at().

**Parameters:**

- `job_name` — The registered job name (e.g., "SendEmail")
- `delay_secs` — Number of seconds to wait before the job becomes eligible
- `args` — A map of arguments to pass to the job's perform block

**Returns:** Result containing the job ID string or an error

**Examples:**

```ntnt
enqueue_in("SendEmail", 3600, map { "to": "alice@example.com" })  // Send email in 1 hour
enqueue_in("PurgeCache", 300, map {})  // Purge cache in 5 minutes
```

**See also:** `enqueue_at`, `enqueue`

---

#### `enqueue_into`

```ntnt
enqueue_into(batch_id_or_handle: String | Map, job_type: String, args: Map) -> Result<String, String>
```

Dynamically add a job to a sealed batch.

Add one JSON map (1 MiB encoded member limit) with its counts, or reject it if closure won. A live duplicate does not increase either count. Inspect an unconfirmed candidate before deciding whether to retry.

**Parameters:**

- `batch_id_or_handle` — Batch ID string or batch handle map (from batch_id() or batch())
- `job_type` — The registered job type name
- `args` — The job payload map

**Returns:** Result<String, String> — Ok(job_id) or Err(message)

**Examples:**

```ntnt
enqueue_into(unwrap(batch_id()), "ProcessChild", map { "id": child.id })  // Add a child job to the current batch
```

**See also:** `batch`, `batch_id`, `enqueue`, `seal`

---

#### `job_reconciliation`

```ntnt
job_reconciliation(opts?: Map) -> Result<Map, String>
```

Inspect one page of unresolved jobs or a single unresolved attempt.

Read only. Uses the configured queue or an existing default store, not test capture. job_timeout means perform reached its configured limit. Public Redis/Valkey reasons distinguish kv_setup_timeout, kv_reply_lost and kv_cleanup_interrupted (primary confirmed). job_store_timeout means a Redis/Valkey job-state command timed out, possibly a read. Verify earlier effects before resolving. job_control_unconfirmed means a job-control write may have committed; inspect the target. The on_failure_ prefix identifies the handler; on_failure_panic means the handler panicked. unknown_since_ms records when uncertainty was observed, not when the external effect occurred. child_admissions, when present, lists unconfirmed candidate_id or batch_id and partial bulk results (failed_index, created_ids). A final truncated record means incomplete evidence. Check the children independently. Inspect reason and next_action. For supported cases, pass observation_id (not attempt_id) to resolve_job only after independently verifying external effects. No payload, raw error or claim token. Follow next_cursor until null even on empty pages. Nonzero unreadable means the result is incomplete. No replay.

**Parameters:**

- `opts` — Optional string fields: job_id or cursor, and an exact queue filter

**Returns:** Ok(Map) with schema_version, sampled_at_ms, items, unreadable and next_cursor

**Examples:**

```ntnt
job_reconciliation()  // Start a reconciliation scan
job_reconciliation(map { "queue": "mail" })  // Inspect unresolved mail jobs
```

**Errors:**

- **Err**: Invalid options, unavailable storage or an unmatched/unreadable ID — *Fix: Check the query and store; do not infer an outcome from an error*

**See also:** `resolve_job`, `job_resolution`, `job_status`, `list_jobs`

---

#### `job_resolution`

```ntnt
job_resolution(job_id: String) -> Result<Map, String>
```

Read the retained decision for one resolved job, independently of job history.

Restrict access to the actor, reason and evidence reference. An absent receipt is not evidence of an unresolved job or permission to replay it.

**Parameters:**

- `job_id` — The original job ID

**Returns:** Ok(Map) with decision_id, resolved_at_ms and the recorded decision

**Examples:**

```ntnt
job_resolution(id)  // Check the retained receipt
job_resolution("abc-123")  // Look up a prior decision by job ID
```

**Errors:**

- **Err**: Missing, expired or unreadable receipt — *Fix: Inspect the job and external system; never infer success*

**See also:** `resolve_job`, `job_reconciliation`

---

#### `job_status`

```ntnt
job_status(job_id: String) -> Result<Map, String>
```

Get the current status and data for a job by its ID.

Returns the full job data map including status, type, queue, payload, attempts, and timestamps. Claimed/active records include worker_id, claim_token, execution_phase and lease_expires_at_ms. Expired executing leases become outcome_unknown, never automatically retried or expired as history. Worker-recorded uncertainty includes recovery_reason (such as job_timeout or kv_reply_lost) and recovered_at_ms. Check the reason and verify the effects of both perform and any failure handler before resolving. Inspect child_admissions for failed child publications when present. Legacy active records without leases are shown as outcome_unknown. A resolved attempt has resolved_at_ms and status completed or resolved_non_success. Its audit receipt is separate (job_resolution). Returns an error if the job ID is not found.

**Parameters:**

- `job_id` — The job ID returned by enqueue()

**Returns:** Result containing the job data map or an error

**Examples:**

```ntnt
job_status("abc-123")  // Check job status
```

---

#### `jobs_status`

```ntnt
jobs_status() -> Result<Map, String>
```

Read aggregate status of the shared job store, not worker-process counters.

Same schema as ntnt jobs status --json. Check complete and each metric's quality before interpreting a count. An incomplete zero is unknown, not an empty queue. Walks all job records; this is not an atomic queue snapshot.

**Returns:** Ok(Map) with schema_version, scope, sampled_at_ms, complete, counts, due and recovery

**Examples:**

```ntnt
jobs_status()  // Read shared queue status once
unwrap(jobs_status())["due"]["now"]  // Inspect the due count and its quality
```

**Errors:**

- **Err**: Queue unavailable or testing mode — *Fix: Check the configured persistent store and read permissions*

**See also:** `job_reconciliation`, `job_status`, `queue_status`, `worker_status`

---

#### `list_jobs`

```ntnt
list_jobs(opts?: Map) -> Result<Array<Map>, String>
```

List jobs with optional status and queue filters.

Returns an array of job data maps. Pass a map with optional "status" and/or "queue" keys to filter. Pass "limit" to cap the result count (default 100). A job that vanishes after the scan is skipped. A storage read error fails the listing instead of returning partial results.

**Parameters:**

- `opts` — Optional filter map with "status", "queue", "limit" keys

**Returns:** Ok(Array of job data Maps)

**Examples:**

```ntnt
list_jobs()  // List all jobs (up to 100)
list_jobs(map { "status": "failed" })  // List failed jobs
list_jobs(map { "status": "dead", "limit": 10 })  // List up to 10 dead jobs
```

**See also:** `job_status`, `retry_job`

---

#### `pause_queue`

```ntnt
pause_queue(queue: String) -> Result<Unit, String>
```

Pause a queue before new executions. Already authorized jobs can finish. Due jobs can still age-expire while paused, without running their bodies.

**Examples:**

```ntnt
pause_queue("emails")  // Stop processing the emails queue
```

---

#### `queue_status`

```ntnt
queue_status(queue: String) -> Map
```

Get the current status of a queue, including whether it is paused.

**Examples:**

```ntnt
queue_status("emails")  // Check if emails queue is paused
```

---

#### `resolve_job`

```ntnt
resolve_job(job_id: String, decision: Map) -> Result<Map, String>
```

Record a verified outcome for one unchanged uncertain attempt. Never replay it.

Use the exact observation_id from job_reconciliation. Require independent confirmation of success or non_success. A timeout alone proves neither. An identical decision returns the original retained receipt, even after clearing job history. A conflicting decision fails. The caller supplies actor; authenticate and authorize it separately. Never include secrets.

**Parameters:**

- `job_id` — ID of the unresolved job
- `decision` — String fields observation_id, outcome, actor, reason and optional evidence_ref

**Returns:** Ok(Map) with the retained decision and receipt metadata

**Examples:**

```ntnt
resolve_job(id, decision)  // Confirm the inspected outcome without retrying
resolve_job(id, map { "observation_id": observed, "outcome": "success", "actor": actor, "reason": "Delivery verified" })  // Record verified success
```

**Errors:**

- **Err**: Invalid, stale, conflicting or unconfirmed decision — *Fix: Read job_resolution before repeating the identical request*

**See also:** `job_reconciliation`, `job_resolution`

---

#### `resume_queue`

```ntnt
resume_queue(queue: String) -> Result<Unit, String>
```

Resume a queue — its jobs are eligible at the next matching poll.

**Examples:**

```ntnt
resume_queue("emails")  // Resume processing the emails queue
```

---

#### `retry_job`

```ntnt
retry_job(job_id: String) -> Result<Bool, String>
```

Re-queue a failed or dead job for another attempt.

Resets the job's status to pending and clears its attempts and errors. A retry already in backoff keeps its scheduled time. Returns Ok(true) on success, Ok(false) unless the status is retrying, failed or dead. This never replays an outcome_unknown job. Retrying a dead member of a new tracked batch detaches it; the original outcome does not change.

**Parameters:**

- `job_id` — The ID of the job to retry

**Returns:** Ok(true) if the job was re-queued, Ok(false) if the status is not retryable

**Examples:**

```ntnt
retry_job("abc123")  // Re-queue a failed job
```

**See also:** `cancel_job`, `job_status`

---

#### `scale_workers`

```ntnt
scale_workers(band_name: String, count: Int) -> Result<Unit, String>
```

Scale the number of worker threads for a named band up or down.

Accepts a target count. New workers initialize asynchronously and can fail setup after this call succeeds. Excess workers cancel cooperatively. The band must exist in a pool started by work_async() or work_jobs().

**Parameters:**

- `band_name` — The band to scale (e.g. "critical", "high", "normal", "low")
- `count` — Target number of concurrent workers for this band (>= 1)

**Returns:** Ok(Unit) on success, Err(String) if band not found or count < 1

**Examples:**

```ntnt
scale_workers("critical", 8)  // Scale critical band to 8 workers
scale_workers("normal", 1)  // Scale normal band down to 1 worker
```

**See also:** `work_async`, `worker_status`

---

#### `seal`

```ntnt
seal(batch_handle: Map) -> Result<Unit, String>
```

Publish a tracked batch and its distinct members together.

Persistent stores accept up to 256 buffered inputs and 1 MiB of encoded member records, ready keys, uniqueness keys and summary. Repeated unique inputs count once. No members become visible before commit. An empty batch completes immediately. Testing mode only captures jobs in memory.

**Parameters:**

- `batch_handle` — The batch handle returned by batch()

**Returns:** Result<Unit, String>

**Examples:**

```ntnt
seal(b)  // Seal a batch after buffering all jobs
```

**Gotchas:**

- The callback options on batch() do not invoke application code.
- Idempotency is sequential only. Calling seal() after a batch is already sealed returns Ok (no-op). However, concurrent seal() calls while the first seal is still in progress return an error. Do not call seal() from multiple threads simultaneously.
- An unconfirmed seal is never resubmitted. Inspect the batch by ID. After a definite rejection the original buffer can be sealed again.

**See also:** `batch`, `batch_status`

---

#### `work_async`

```ntnt
work_async(opts?: Map) -> Array<TaskHandle>
```

Start one or more background worker threads that process jobs from the queue.

On success returns an Array of TaskHandles (even for a single worker) that can be used with cancel_task() to stop the workers. Workers run until cancelled. If configure_queue() hasn't been called, auto-initializes with the default SQLite store.   - "poll_interval": poll interval in milliseconds (default 1000)   - "concurrency": number of parallel worker threads (default 1)   - "queues": only claim matching queues; omit for all, [] for none Control options: "control_socket" and "worker_group" override NTNT_CONTROL_SOCKET and NTNT_WORKER_GROUP. Paths resolve from the source project; see docs/worker-control.md. This call waits for every initial worker to finish loading the source before returning handles or allowing claims. There is no fixed time limit on this wait. Ownership or replay failures raise a startup error. Cancellation before publication raises a startup error without handles. After publication, cancel workers individually with their handles. Starting another pool transfers control, not cancellation. Handles cover only the initial workers. Those added by scale_workers() have no returned handles and can keep processing the old queue after replacement.

**Parameters:**

- `opts` — Optional configuration map:

**Returns:** Array of TaskHandles (one per worker)

**Examples:**

```ntnt
work_async()  // Start a single background worker
work_async(map { "concurrency": 4, "poll_interval": 500 })  // Start 4 workers polling every 500ms
work_async(map { "queues": ["emails", "payments"] })  // Process only specific queues
```

**See also:** `work_jobs`, `cancel_task`

---

#### `work_jobs`

```ntnt
work_jobs(opts?: Map) -> Unit
```

Run a blocking worker loop that processes jobs from the queue.

Runs on the current thread until interrupted (Ctrl-C) or cancelled via cooperative cancellation. Typically called at the end of a worker script. If configure_queue() hasn't been called, auto-initializes with the default SQLite store. No initial worker can claim jobs until all finish loading the source. There is no fixed time limit on this wait. A replay failure raises a startup error rather than waiting with no workers. Cooperative cancellation before publication returns Unit without starting the pool, unless an initializer failure is already queued. In that case the call raises the failure. A blocked initializer may keep its task slot until it returns. After startup, cancelling the caller signals only this pool's workers, including those added by scaling. An already-published replacement keeps its workers and control socket. Cleanup does not wait for another pool to finish replaying the entry file.   - "poll_interval": poll interval in milliseconds (default 1000)   - "queues": only claim matching queues; omit for all, [] for none   - "control_socket": Unix endpoint path (env: NTNT_CONTROL_SOCKET)   - "worker_group": stable group name (env: NTNT_WORKER_GROUP; default "default")

**Parameters:**

- `opts` — Optional configuration map:

**Returns:** Unit (blocks until cancelled)

**Examples:**

```ntnt
work_jobs()  // Run a blocking worker (at end of worker script)
work_jobs(map { "poll_interval": 500 })  // Poll every 500ms
```

**See also:** `work_async`, `enqueue`

---

#### `worker_status`

```ntnt
worker_status() -> Map
```

Return a status snapshot of the job worker system.

Returns a map with per-band stats and a system-wide pending count. Requires work_async() to have been called to populate band data.

**Returns:** Map with keys: "bands" (Array of per-band stat maps), "pending" (Int total pending jobs)

**Examples:**

```ntnt
worker_status()  // Get current worker and queue stats
```

**See also:** `work_async`, `scale_workers`

---

## std/json

JSON parsing and serialization

```ntnt
import { parse_json, stringify, stringify_pretty } from "std/json"
```

### Functions

| Function | Description |
|----------|-------------|
| [`parse_json`](#parse_json) | Parses a JSON string into a value. |
| [`stringify`](#stringify) | Converts a value to a compact JSON string. |
| [`stringify_pretty`](#stringify_pretty) | Converts a value to a pretty-printed JSON string with indentation. |

#### `parse_json`

```ntnt
parse_json(json_str: String) -> Result<Any, String>
```

Parses a JSON string into a value.

Returns Ok with the parsed value on success, or Err with a descriptive parse error message. Supports all JSON types: objects become Maps, arrays become Arrays, numbers become Int or Float, and null becomes None.

**Parameters:**

- `json_str` — The JSON string to parse, or None/Unit (returns Err gracefully)

**Returns:** Result containing the parsed value or an error message

**Examples:**

```ntnt
parse_json("{\"key\": \"value\"}")  // => Ok(map { "key": "value" })  // Parse JSON object
parse_json("null")  // => Ok(None)  // JSON null becomes None
parse_json(None)  // => Err("...None/null...")  // None input returns Err, not thrown error
```

**Errors:**

- **TypeError**: parse_json() requires a JSON string — *Fix: Pass a string argument*

**Gotchas:**

- JSON null is parsed as None (not Unit), enabling round-trip with stringify(None) → "null"

**See also:** `stringify`, `stringify_pretty`

*Since v0.1.0*

---

#### `stringify`

```ntnt
stringify(value: Any) -> String
```

Converts a value to a compact JSON string.

Maps, arrays, strings, numbers, booleans, and Unit are serialized to their JSON equivalents. Structs are serialized as JSON objects. Some(v) and Ok(v) become v, and None becomes null. An Err becomes its text with a warning.

**Parameters:**

- `value` — The value to serialize

**Returns:** Compact JSON string with no extra whitespace

**Examples:**

```ntnt
stringify(map { "key": "value" })  // => "{\"key\":\"value\"}"  // Compact JSON
stringify(None)  // => "null"  // None serializes to null
stringify(Some(42))  // => "42"  // Some unwraps to inner value
```

**Gotchas:**

- Both None and Unit serialize to JSON null

**See also:** `stringify_pretty`, `parse_json`

*Since v0.1.0*

---

#### `stringify_pretty`

```ntnt
stringify_pretty(value: Any) -> String
```

Converts a value to a pretty-printed JSON string with indentation.

Behaves identically to stringify() but formats the output with newlines and 2-space indentation for readability. None becomes null, Some(v) becomes v.

**Parameters:**

- `value` — The value to serialize

**Returns:** Indented JSON string for human readability

**Examples:**

```ntnt
stringify_pretty(map { "a": 1 })  // Pretty-printed with newlines and indentation
```

**See also:** `stringify`, `parse_json`

*Since v0.1.0*

---

## std/kv

Key-value store with SQLite and Redis/Valkey backends

```ntnt
import { open, close, with_store } from "std/kv"
```

### Functions

| Function | Description |
|----------|-------------|
| [`close`](#close) | Release an open store. Persistent data is not deleted. All copies of the handle become invalid. Already acquired operations may finish before the connection is released. No operation is retried. |
| [`decr`](#decr) | Atomically decrement an integer value by 1. |
| [`decr_by`](#decr_by) | Atomically decrement an integer value by amount. |
| [`del`](#del) | Delete a key from the KV store. |
| [`expire`](#expire) | Set a TTL (time-to-live) on an existing key. |
| [`flush`](#flush) | Delete all keys from the KV store. |
| [`get`](#get) | Get a value by key from the KV store. |
| [`get_float`](#get_float) | Get a value by key and convert it to a float. |
| [`get_int`](#get_int) | Get a value by key and convert it to an integer. |
| [`get_json`](#get_json) | Get a value by key and parse it as JSON. |
| [`get_str`](#get_str) | Get a value by key and convert it to a string. |
| [`has`](#has) | Check if a key exists in the KV store. |
| [`incr`](#incr) | Atomically increment an integer value by 1. |
| [`incr_by`](#incr_by) | Atomically increment an integer value by amount. |
| [`list`](#list) | List keys in the KV store, optionally filtered by prefix. |
| [`open`](#open) | Open a KV store connection. Reuse it or call close() when finished; dropping the handle alone does not release the connection. |
| [`set`](#set) | Set a key-value pair in the KV store. |
| [`set_nx`](#set_nx) | Set a key only if it doesn't already exist (atomic NX operation). |
| [`ttl`](#ttl) | Get the remaining TTL (time-to-live) for a key in seconds. |
| [`with_store`](#with_store) | Run a callback with a temporary store. Return its value or propagate its error unchanged. The store closes when the call returns or unwinds; escaped copies are then invalid. Do not return the handle for later use. The same optional Redis/Valkey deadlines as open() apply to this store. |

#### `close`

```ntnt
close(kv: KVStore) -> Result<Bool, String>
```

Release an open store. Persistent data is not deleted. All copies of the handle become invalid. Already acquired operations may finish before the connection is released. No operation is retried.

**Parameters:**

- `kv` — The complete, unmodified handle from open().

**Returns:** Ok(true) on removal, Ok(false) if already absent, Err for an invalid handle.

**Examples:**

```ntnt
close(cache)  // Release a store
close(cache)  // Returns Ok(false) when already closed
```

**Errors:**

- **Err**: Invalid KV close handle — *Fix: Pass the unmodified store returned by open()*

**See also:** `open`, `with_store`

---

#### `decr`

```ntnt
decr(kv: KVStore, key: String) -> Result<Int, String>
```

Atomically decrement an integer value by 1.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to decrement

**Returns:** The exact new Int, or Err for a non-integer value or overflow. Neither error changes the key or its expiry.

**Examples:**

```ntnt
decr(kv, "stock")  // => Ok(-1)  // Decrement a missing counter from zero
```

**Errors:**

- **Err**: Non-integer counter or overflow — *Fix: Use an Int, not numeric text, and keep the change and result in the signed 64-bit range*

**See also:** `incr`, `incr_by`, `decr_by`

---

#### `decr_by`

```ntnt
decr_by(kv: KVStore, key: String, amount: Int) -> Result<Int, String>
```

Atomically decrement an integer value by amount.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to decrement
- `amount` — Integer to subtract

**Returns:** The exact new Int, or Err for a non-integer value or overflow. Neither error changes the key or its expiry.

**Examples:**

```ntnt
decr_by(kv, "stock", 3)  // => Ok(-3)  // Subtract 3 from a counter
```

**Errors:**

- **Err**: Non-integer counter or overflow — *Fix: Use an Int, not numeric text, and keep the change and result in the signed 64-bit range*

**See also:** `incr`, `decr`, `incr_by`

---

#### `del`

```ntnt
del(kv: KVStore, key: String) -> Result<Bool, String>
```

Delete a key from the KV store.

Returns true if the key existed and was deleted, false if it didn't exist.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to delete

**Returns:** Result containing true if deleted, false if not found

**Examples:**

```ntnt
del(cache, "user:123")  // Delete a key
```

---

#### `expire`

```ntnt
expire(kv: KVStore, key: String, seconds: Int) -> Result<Bool, String>
```

Set a TTL (time-to-live) on an existing key.

Returns true if the key exists and TTL was set, false if key doesn't exist.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to set expiration on
- `seconds` — Number of seconds until expiration

**Returns:** Result containing true if TTL was set, false if key not found

**Examples:**

```ntnt
expire(cache, "user:123", 600)  // Expire in 10 minutes
```

---

#### `flush`

```ntnt
flush(kv: KVStore) -> Result<Unit, String>
```

Delete all keys from the KV store.

Use with caution - this removes all data. Useful for tests and resets.

**Parameters:**

- `kv` — The KV store handle from open()

**Returns:** Result indicating success or error

**Examples:**

```ntnt
flush(cache)  // Clear all cached data
```

---

#### `get`

```ntnt
get(kv: KVStore, key: String) -> Result<Option<Any>, String>
```

Get a value by key from the KV store.

Returns None if the key doesn't exist or has expired. Values are automatically deserialized to their original type.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to retrieve

**Returns:** Result containing Some(value) or None if not found

**Examples:**

```ntnt
get(cache, "user:123")  // Get user by key
get(cache, "session:abc")  // Get session data
```

---

#### `get_float`

```ntnt
get_float(kv: KVStore, key: String, default?: Float) -> Float
```

Get a value by key and convert it to a float.

Returns the default (or 0.0) if the key is missing or the value cannot be parsed.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to retrieve
- `default` — (optional) Float to return on miss or parse failure

**Returns:** The parsed float or default

**Examples:**

```ntnt
get_float(cache, "stats:rate")  // => 0.0  // Missing key returns 0.0
get_float(cache, "stats:rate", 1.5)  // => 1.5  // Default on miss
get_float(cache, "stats:rate", 2.5)  // => 2.5  // \"none\" returns default
```

---

#### `get_int`

```ntnt
get_int(kv: KVStore, key: String, default?: Int) -> Int
```

Get a value by key and convert it to an integer.

Returns the default (or 0) if the key is missing or the value cannot be parsed.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to retrieve
- `default` — (optional) Integer to return on miss or parse failure

**Returns:** The parsed integer or default

**Examples:**

```ntnt
get_int(cache, "stats:success")  // => 0  // Missing key returns 0
get_int(cache, "stats:success", 42)  // => 42  // Default on miss
get_int(cache, "stats:success", 7)  // => 7  // \"none\" returns default
```

---

#### `get_json`

```ntnt
get_json(kv: KVStore, key: String, default?: Any) -> Any
```

Get a value by key and parse it as JSON.

Returns the default (or None) if the key is missing or JSON parsing fails.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to retrieve
- `default` — (optional) Value to return on miss or parse failure

**Returns:** The parsed JSON value or default

**Examples:**

```ntnt
get_json(cache, "cache:site", None)  // => None  // Missing key returns None
get_json(cache, "cache:site", map {})  // => map {}  // Default on parse failure
get_json(cache, "cache:site", map {})  // => map {}  // \"none\" returns default
```

---

#### `get_str`

```ntnt
get_str(kv: KVStore, key: String, default?: String) -> String
```

Get a value by key and convert it to a string.

Returns the default (or empty string) if the key is missing or the value is empty/"none" after trimming.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to retrieve
- `default` — (optional) String to return on miss or empty value

**Returns:** The string value or default

**Examples:**

```ntnt
get_str(cache, "user:name")  // => ""  // Missing key returns empty string
get_str(cache, "user:name", "guest")  // => "guest"  // Default on miss
get_str(cache, "user:name", "guest")  // => "guest"  // \"none\" returns default
get_str(cache, "user:name")  // => "alice"  // Whitespace is trimmed
```

---

#### `has`

```ntnt
has(kv: KVStore, key: String) -> Result<Bool, String>
```

Check if a key exists in the KV store.

Returns false for expired keys.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to check

**Returns:** Result containing true if exists, false otherwise

**Examples:**

```ntnt
has(cache, "user:123")  // Check if key exists
```

---

#### `incr`

```ntnt
incr(kv: KVStore, key: String) -> Result<Int, String>
```

Atomically increment an integer value by 1.

If the key doesn't exist, it is created with value = 1 (effectively starting from 0). Preserves any existing TTL on the key — does not reset it. Redis 6.0+ and Valkey preserve the exact expiry with SET KEEPTTL.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to increment

**Returns:** The exact new Int, or Err for a non-integer value or overflow. Neither error changes the key or its expiry.

**Examples:**

```ntnt
incr(kv, "page_views")  // => Ok(1)  // Increment a counter from zero
```

**Errors:**

- **Err**: Non-integer counter or overflow — *Fix: Use an Int, not numeric text, and keep the change and result in the signed 64-bit range*

**See also:** `decr`, `incr_by`, `decr_by`, `expire`, `set`

---

#### `incr_by`

```ntnt
incr_by(kv: KVStore, key: String, amount: Int) -> Result<Int, String>
```

Atomically increment an integer value by amount.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to increment
- `amount` — Integer to add

**Returns:** The exact new Int, or Err for a non-integer value or overflow. Neither error changes the key or its expiry.

**Examples:**

```ntnt
incr_by(kv, "score", 10)  // => Ok(10)  // Add 10 to a score counter
```

**Errors:**

- **Err**: Non-integer counter or overflow — *Fix: Use an Int, not numeric text, and keep the change and result in the signed 64-bit range*

**See also:** `incr`, `decr`, `decr_by`

---

#### `list`

```ntnt
list(kv: KVStore, prefix?: String) -> Result<Array<String>, String>
```

List keys in the KV store, optionally filtered by prefix.

Without a prefix, returns all keys (use sparingly on large stores).

**Parameters:**

- `kv` — The KV store handle from open()
- `prefix` — Optional prefix to filter keys

**Returns:** Result containing array of matching key names

**Examples:**

```ntnt
list(cache, "user:")  // List all user keys
list(cache, "session:")  // List all session keys
list(cache)  // List all keys
```

---

#### `open`

```ntnt
open(url: String, options?: Map) -> Result<KVStore, String>
```

Open a KV store connection. Reuse it or call close() when finished; dropping the handle alone does not release the connection.

For SQLite (bundled, zero-config), pass a file path or ":memory:". For Redis/Valkey (production), pass a URL like "redis://host:6379". redis:// and valkey:// connect in plaintext. rediss:// and valkeys:// connect over TLS: the server certificate must chain to the host CA store (SSL_CERT_FILE / SSL_CERT_DIR select a private CA) and be valid for the URL's host name. There is no unverified mode (#insecure is rejected) and no plaintext fallback. Trust is read once per process. By default Redis and Valkey include host trust, lookup, TCP, TLS and setup in a 10-second budget. Additional ordinary plaintext addresses get fresh budgets. TLS shares one budget and uses the first TCP peer. Set connect_timeout_ms to share one budget across all addresses. Timing out does not cancel a native hostname lookup already underway. Use backoff on setup failures; native lookups share bounded capacity. Set operation_timeout_ms to bound each command or whole pipeline through the last reply, not a lock wait or multi-command workflow. Set idle_timeout_ms to limit silence during a command or pipeline. Redis bytes read or written restart only this limit. Time between commands does not count. All settings apply again on reconnect. A rejection or partial setup response involving AUTH, HELLO or SELECT stops the attempt, even if another address is available. The connection budget does not limit later commands or pipelines. By default a stalled peer can still block ordinary callers. On connection loss the client discards the socket without resending the command. A later operation can reconnect on the same handle. Check the outcome before retrying a write: it may have committed.

**Parameters:**

- `url` — Connection string: file path for SQLite, redis://, rediss://, valkey:// or valkeys:// URL for Redis/Valkey
- `options` — Optional Redis/Valkey map: connect_timeout_ms, idle_timeout_ms and/or operation_timeout_ms, integer milliseconds from 1 to 4294967295. Unknown keys are rejected.

**Returns:** Ok with the store handle. Invalid options and connection failures raise errors.

**Examples:**

```ntnt
open("redis://localhost", map { "operation_timeout_ms": 2000 })  // Limit each exchange
open("cache.db")  // Open SQLite KV store
open(":memory:")  // Open in-memory SQLite KV store
open("redis://localhost:6379")  // Open Redis connection
open("valkey://localhost:6379/0")  // Open Valkey connection with database 0
open("rediss://:secret@cache.example.com:6380/0")  // Open Redis over verified TLS
```

**Errors:**

- **TypeError**: Invalid timeout options — *Fix: Use a map of positive integer milliseconds on Redis or Valkey*
- **RuntimeError**: Connection setup failed or timed out — *Fix: Use try { unwrap(open(url, limits)) } to catch the failure*

---

#### `set`

```ntnt
set(kv: KVStore, key: String, value: Any, opts?: Map) -> Result<Unit, String>
```

Set a key-value pair in the KV store.

Values are automatically serialized. Maps and arrays are stored as JSON. `Some(x)` and `Ok(x)` are stored as `x`. Setting a value to None deletes the key. KV rejects `Err`, functions and opaque values such as TCP sockets. Do not store handles: KV handles can be saved as maps. Maps and lists can nest up to 127 levels on SQLite or 126 on Redis/Valkey. A deeper value is refused without changing the key or its expiry.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to set
- `value` — The value to store (string, int, float, bool, map, or array)
- `opts` — Optional map with "ttl" key for expiration in seconds

**Returns:** Result indicating success or error

**Examples:**

```ntnt
set(cache, "user:123", map { "name": "Alice" })  // Set without TTL
set(cache, "session:abc", token, map { "ttl": 3600 })  // Set with 1 hour TTL
```

---

#### `set_nx`

```ntnt
set_nx(handle: KVStore, key: String, value: Any, opts?: Map) -> Result<Bool, String>
```

Set a key only if it doesn't already exist (atomic NX operation).

Returns Ok(true) if the key was set (it did not exist before), or Ok(false) if the key already existed. For SQLite, expired keys are treated as non-existent. For Redis, uses SET NX which is atomic. Values are stored as `set` stores them, including the same nesting limits. None is refused because there is nothing to store.

**Parameters:**

- `handle` — The KV store handle from open()
- `key` — The key to set
- `value` — The value to store
- `opts` — Optional map with "ttl" key (seconds until expiry)

**Returns:** Ok(true) if set, Ok(false) if key existed

**Examples:**

```ntnt
set_nx(kv, "lock:job:123", "worker-1")  // => Ok(true)  // Acquire lock
set_nx(kv, "lock:job:123", "worker-2")  // => Ok(false)  // Lock already held
set_nx(kv, "session:abc", data, map { "ttl": 3600 })  // Set with TTL
```

**See also:** `set`, `get`, `del`

---

#### `ttl`

```ntnt
ttl(kv: KVStore, key: String) -> Result<Option<Int>, String>
```

Get the remaining TTL (time-to-live) for a key in seconds.

Returns None if the key doesn't exist or has no expiration set.

**Parameters:**

- `kv` — The KV store handle from open()
- `key` — The key to check TTL for

**Returns:** Result containing Some(seconds) or None

**Examples:**

```ntnt
ttl(cache, "session:abc")  // Get remaining TTL
```

---

#### `with_store`

```ntnt
with_store(url: String, callback: Function, options?: Map) -> Any
```

Run a callback with a temporary store. Return its value or propagate its error unchanged. The store closes when the call returns or unwinds; escaped copies are then invalid. Do not return the handle for later use. The same optional Redis/Valkey deadlines as open() apply to this store.

**Parameters:**

- `url` — A SQLite path, :memory:, or Redis/Valkey URL as for open().
- `callback` — Function accepting one KV store handle.
- `options` — Optional Redis/Valkey wait limits as for open().

**Returns:** The callback result, without an extra Result wrapper.

**Examples:**

```ntnt
with_store(":memory:", fn(kv) { get_int(kv, "count", 0) })  // Temporary store
with_store("cache.db", fn(kv) { has(kv, "status") })  // Scoped lookup
```

**Errors:**

- **RuntimeError**: Store open or callback failure — *Fix: Check the store URL and the callback error; cleanup does not retry the call*
- **TypeError**: with_store() requires a callable second argument — *Fix: Pass a function that accepts the store*

**See also:** `open`, `close`

---

## std/log

Structured logging with configurable levels and JSON context

```ntnt
import { log_debug, log_info, log_warn } from "std/log"
```

### Functions

| Function | Description |
|----------|-------------|
| [`log_debug`](#log_debug) | Log a message at DEBUG level. |
| [`log_error`](#log_error) | Log a message at ERROR level. |
| [`log_info`](#log_info) | Log a message at INFO level. |
| [`log_warn`](#log_warn) | Log a message at WARN level. |
| [`request_logger`](#request_logger) | Create a request logging middleware function. |
| [`set_log_level`](#set_log_level) | Set the global log level. |

#### `log_debug`

```ntnt
log_debug(message: String, data?: Any) -> Unit
```

Log a message at DEBUG level.

Debug logs are for detailed diagnostic information during development. They are hidden by default (log level is INFO). Use `set_log_level("debug")` to enable. Output goes to stderr in the format: `2026-02-02T10:30:00Z [DEBUG] message {"context":"data"}`

**Parameters:**

- `message` — The log message.
- `data` — Optional context data to serialize as JSON.

**Returns:** Unit

**Examples:**

```ntnt
log_debug("Processing request", map { "id": 123 })  // Debug with context
log_debug("Checkpoint reached")  // Simple debug message
```

**See also:** `log_info`, `log_warn`, `log_error`, `set_log_level`

*Since v0.3.11*

---

#### `log_error`

```ntnt
log_error(message: String, data?: Any) -> Unit
```

Log a message at ERROR level.

Error logs are for serious problems that may prevent normal operation. Output goes to stderr in the format: `2026-02-02T10:30:00Z [ERROR] message {"context":"data"}`

**Parameters:**

- `message` — The log message.
- `data` — Optional context data to serialize as JSON.

**Returns:** Unit

**Examples:**

```ntnt
log_error("Database connection failed", map { "host": "db.example.com" })  // Error with context
log_error("Critical failure")  // Simple error message
```

**See also:** `log_debug`, `log_info`, `log_warn`, `set_log_level`

*Since v0.3.11*

---

#### `log_info`

```ntnt
log_info(message: String, data?: Any) -> Unit
```

Log a message at INFO level.

Info logs are for general operational information. This is the default log level. Output goes to stderr in the format: `2026-02-02T10:30:00Z [INFO] message {"context":"data"}`

**Parameters:**

- `message` — The log message.
- `data` — Optional context data to serialize as JSON.

**Returns:** Unit

**Examples:**

```ntnt
log_info("Server started", map { "port": 8080 })  // Info with context
log_info("User logged in")  // Simple info message
```

**See also:** `log_debug`, `log_warn`, `log_error`, `set_log_level`

*Since v0.3.11*

---

#### `log_warn`

```ntnt
log_warn(message: String, data?: Any) -> Unit
```

Log a message at WARN level.

Warn logs are for potentially harmful situations or unexpected behavior that doesn't prevent operation. Output goes to stderr in the format: `2026-02-02T10:30:00Z [WARN] message {"context":"data"}`

**Parameters:**

- `message` — The log message.
- `data` — Optional context data to serialize as JSON.

**Returns:** Unit

**Examples:**

```ntnt
log_warn("Rate limit approaching", map { "current": 95, "max": 100 })  // Warning with context
log_warn("Deprecated API called")  // Simple warning
```

**See also:** `log_debug`, `log_info`, `log_error`, `set_log_level`

*Since v0.3.11*

---

#### `request_logger`

```ntnt
request_logger() -> Function
```

Create a request logging middleware function.

Returns a function suitable for use with `use_middleware()` that logs incoming HTTP requests at INFO level. Logs the HTTP method and path for each request.

**Returns:** A middleware function that logs requests.

**Examples:**

```ntnt
use_middleware(request_logger())  // Log all incoming requests
```

**See also:** `log_info`, `use_middleware`

*Since v0.3.11*

---

#### `set_log_level`

```ntnt
set_log_level(level: String) -> Unit
```

Set the global log level.

Controls which log messages are output. Messages below the set level are silently ignored. Valid levels: "debug", "info", "warn", "error". Default is "info".

**Parameters:**

- `level` — The log level name: "debug", "info", "warn", or "error".

**Returns:** Unit

**Examples:**

```ntnt
set_log_level("debug")  // Enable debug logging
set_log_level("error")  // Only show errors
```

**Errors:**

- **TypeError**: Invalid log level — *Fix: Use 'debug', 'info', 'warn', or 'error'*

**See also:** `log_debug`, `log_info`, `log_warn`, `log_error`

*Since v0.3.11*

---

## std/markdown

```ntnt
import { to_html, to_html_safe, parse_blocks } from "std/markdown"
```

### Functions

| Function | Description |
|----------|-------------|
| [`parse_blocks`](#parse_blocks) | Parse Markdown into ordered, non-overlapping top-level blocks. |
| [`replace_source_range`](#replace_source_range) | Replace an inclusive-start, exclusive-end UTF-8 byte range in Markdown source. This pairs with parse_blocks() offsets while preserving every byte outside the range. |
| [`to_html`](#to_html) | Convert a Markdown string to HTML. Supports GitHub Flavored Markdown: tables, strikethrough, task lists, footnotes, heading attributes. Does NOT sanitize HTML — embedded HTML tags, heading attributes and link or image URLs of any scheme (including javascript:) pass through as-is. Use to_html_safe() if the input is untrusted. |
| [`to_html_safe`](#to_html_safe) | Convert user-supplied or untrusted Markdown to HTML without raw HTML, heading attributes or link and image URLs of unsafe schemes. |

#### `parse_blocks`

```ntnt
parse_blocks(markdown: String) -> Array<Map>
```

Parse Markdown into ordered, non-overlapping top-level blocks.

Each block contains kind, inclusive start and exclusive end UTF-8 byte offsets, the exact source slice, plain text, and block-specific metadata. Bytes between blocks remain only in the original input so callers can replace one range without rewriting unrelated whitespace or formatting.

**Parameters:**

- `markdown` — Markdown source to parse.

**Returns:** Ordered maps with kind, start, end, source, text, and meta fields.

**Examples:**

```ntnt
parse_blocks("# Hello\n\nWorld")  // => [{kind: "heading", start: 0, end: 7, source: "# Hello", text: "Hello", meta: {level: 1}}, ...]  // Retain source ranges
```

**Errors:**

- **TypeError**: parse_blocks() requires a String argument — *Fix: Pass Markdown source as a String*

**See also:** `to_html`, `to_html_safe`

*Since v0.5.3*

---

#### `replace_source_range`

```ntnt
replace_source_range(markdown: String, start: Int, end: Int, replacement: String) -> String
```

Replace an inclusive-start, exclusive-end UTF-8 byte range in Markdown source. This pairs with parse_blocks() offsets while preserving every byte outside the range.

**Parameters:**

- `markdown` — Original Markdown source.
- `start` — Inclusive UTF-8 byte offset.
- `end` — Exclusive UTF-8 byte offset.
- `replacement` — Replacement source text.

**Returns:** Markdown with exactly the requested source range replaced.

**Examples:**

```ntnt
replace_source_range("# Chaptér\n\nOld", 12, 15, "New")  // => "# Chaptér\n\nNew"  // Splice a parsed source range
```

**Errors:**

- **RuntimeError**: Invalid Markdown source range — *Fix: Use UTF-8 byte offsets returned by parse_blocks()*

**See also:** `parse_blocks`

*Since v0.5.3*

---

#### `to_html`

```ntnt
to_html(markdown: String) -> String
```

Convert a Markdown string to HTML. Supports GitHub Flavored Markdown: tables, strikethrough, task lists, footnotes, heading attributes. Does NOT sanitize HTML — embedded HTML tags, heading attributes and link or image URLs of any scheme (including javascript:) pass through as-is. Use to_html_safe() if the input is untrusted.

---

#### `to_html_safe`

```ntnt
to_html_safe(markdown: String) -> String
```

Convert user-supplied or untrusted Markdown to HTML without raw HTML, heading attributes or link and image URLs of unsafe schemes.

Embedded HTML tags, HTML blocks and comments are dropped. Heading attribute syntax (`{#id .class key=value}`) stays literal text. Every href and src is relative (including `//host/path`, `?query` and `#fragment`) or uses http, https or mailto: a link with any other scheme (javascript:, data:, vbscript:, file:, ...) renders as its plain text, and such an image as its alt text. Schemes are compared the way browsers read them: after entity decoding, ignoring case, tabs, line breaks and leading or trailing spaces and control characters. Everything else matches to_html(). The guarantee covers the returned HTML only; escape anything you add around it.

**Parameters:**

- `markdown` — Markdown source, possibly user-supplied.

**Returns:** HTML without raw HTML, heading attributes or unsafe link and image URLs.

**Examples:**

```ntnt
to_html_safe("[x](javascript:alert(1)) <b>hi</b>")  // => "<p>x hi</p>\n"  // Unsafe links keep only their text
to_html_safe("[docs](/guide) ![logo](https://example.com/logo.png)")  // => "<p><a href=\"/guide\">docs</a> <img src=\"https://example.com/logo.png\" alt=\"logo\" /></p>\n"  // Relative and https URLs are kept
```

**See also:** `to_html`, `parse_blocks`

---

## std/math

Mathematical functions and constants

```ntnt
import { sin, cos, tan } from "std/math"
```

### Functions

| Function | Description |
|----------|-------------|
| [`acos`](#acos) | Compute the arccosine (inverse cosine) of a value. |
| [`asin`](#asin) | Compute the arcsine (inverse sine) of a value. |
| [`atan`](#atan) | Compute the arctangent (inverse tangent) of a value. |
| [`atan2`](#atan2) | Compute the two-argument arctangent of y and x. |
| [`cbrt`](#cbrt) | Compute the cube root of a value. |
| [`cos`](#cos) | Compute the cosine of an angle in radians. |
| [`cosh`](#cosh) | Compute the hyperbolic cosine of a value. |
| [`degrees`](#degrees) | Convert an angle from radians to degrees. |
| [`exp`](#exp) | Compute e raised to the power of x. |
| [`exp2`](#exp2) | Compute 2 raised to the power of x. |
| [`hypot`](#hypot) | Compute the Euclidean distance sqrt(x^2 + y^2). |
| [`is_finite`](#is_finite) | Check whether a numeric value is finite (not NaN and not infinite). |
| [`is_infinite`](#is_infinite) | Check whether a numeric value is positive or negative infinity. |
| [`is_nan`](#is_nan) | Check whether a numeric value is NaN (Not a Number). |
| [`log`](#log) | Compute the natural logarithm (base e) of a value. |
| [`log10`](#log10) | Compute the base-10 logarithm of a value. |
| [`log2`](#log2) | Compute the base-2 logarithm of a value. |
| [`radians`](#radians) | Convert an angle from degrees to radians. |
| [`random`](#random) | Generate a random floating-point number in [0, 1). |
| [`random_int`](#random_int) | Generate a random integer in the inclusive range [min, max]. |
| [`random_range`](#random_range) | Generate a random float in the half-open range [min, max). |
| [`sin`](#sin) | Compute the sine of an angle in radians. |
| [`sinh`](#sinh) | Compute the hyperbolic sine of a value. |
| [`tan`](#tan) | Compute the tangent of an angle in radians. |
| [`tanh`](#tanh) | Compute the hyperbolic tangent of a value. |

#### `acos`

```ntnt
acos(x: Number) -> Float
```

Compute the arccosine (inverse cosine) of a value.

Returns the angle in radians whose cosine is x. The input must be in the range [-1, 1]; values outside produce NaN.

**Parameters:**

- `x` — A value in the range [-1, 1].

**Returns:** The arccosine of x in radians as a Float.

**Examples:**

```ntnt
acos(1)  // => 0.0  // Arccosine of one
acos(0)  // => 1.5707963267948966  // Arccosine of zero is pi/2
```

**Errors:**

- **TypeError**: acos() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `cos`, `asin`, `atan`, `degrees`

*Since v0.1.0*

---

#### `asin`

```ntnt
asin(x: Number) -> Float
```

Compute the arcsine (inverse sine) of a value.

Returns the angle in radians whose sine is x. The input must be in the range [-1, 1]; values outside produce NaN.

**Parameters:**

- `x` — A value in the range [-1, 1].

**Returns:** The arcsine of x in radians as a Float.

**Examples:**

```ntnt
asin(0)  // => 0.0  // Arcsine of zero
asin(1)  // => 1.5707963267948966  // Arcsine of one is pi/2
```

**Errors:**

- **TypeError**: asin() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `sin`, `acos`, `atan`, `degrees`

*Since v0.1.0*

---

#### `atan`

```ntnt
atan(x: Number) -> Float
```

Compute the arctangent (inverse tangent) of a value.

Returns the angle in radians whose tangent is x.

**Parameters:**

- `x` — The value to compute the arctangent of.

**Returns:** The arctangent of x in radians as a Float.

**Examples:**

```ntnt
atan(0)  // => 0.0  // Arctangent of zero
atan(1)  // => 0.7853981633974483  // Arctangent of one is pi/4
```

**Errors:**

- **TypeError**: atan() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `tan`, `atan2`, `asin`, `acos`, `degrees`

*Since v0.1.0*

---

#### `atan2`

```ntnt
atan2(y: Number, x: Number) -> Float
```

Compute the two-argument arctangent of y and x.

Returns the angle in radians between the positive x-axis and the point (x, y), using the signs of both arguments to determine the correct quadrant.

**Parameters:**

- `y` — The y-coordinate.
- `x` — The x-coordinate.

**Returns:** The angle in radians as a Float.

**Examples:**

```ntnt
atan2(0, 1)  // => 0.0  // Angle to (1,0) is zero
atan2(1, 0)  // => 1.5707963267948966  // Angle to (0,1) is pi/2
```

**Errors:**

- **TypeError**: atan2() requires numbers — *Fix: Pass Int or Float arguments*

**See also:** `atan`, `sin`, `cos`, `tan`, `degrees`

*Since v0.1.0*

---

#### `cbrt`

```ntnt
cbrt(x: Number) -> Float
```

Compute the cube root of a value.

Returns the cube root of x. Works for negative numbers as well.

**Parameters:**

- `x` — The value to take the cube root of.

**Returns:** The cube root of x as a Float.

**Examples:**

```ntnt
cbrt(27)  // => 3.0  // Cube root of 27
cbrt(8)  // => 2.0  // Cube root of 8
cbrt(-8)  // => -2.0  // Cube root of negative 8
```

**Errors:**

- **TypeError**: cbrt() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `hypot`, `exp`, `log`

*Since v0.1.0*

---

#### `cos`

```ntnt
cos(x: Number) -> Float
```

Compute the cosine of an angle in radians.

Returns the cosine of the given angle. Accepts Int or Float.

**Parameters:**

- `x` — The angle in radians.

**Returns:** The cosine of x as a Float.

**Examples:**

```ntnt
cos(0)  // => 1.0  // Cosine of zero
cos(PI)  // => -1.0  // Cosine of pi
```

**Errors:**

- **TypeError**: cos() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `sin`, `tan`, `acos`, `cosh`, `degrees`, `radians`

*Since v0.1.0*

---

#### `cosh`

```ntnt
cosh(x: Number) -> Float
```

Compute the hyperbolic cosine of a value.

Returns the hyperbolic cosine of x. Accepts Int or Float.

**Parameters:**

- `x` — The input value.

**Returns:** The hyperbolic cosine of x as a Float.

**Examples:**

```ntnt
cosh(0)  // => 1.0  // Hyperbolic cosine of zero
cosh(1)  // => 1.5430806348152437  // Hyperbolic cosine of one
```

**Errors:**

- **TypeError**: cosh() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `sinh`, `tanh`, `cos`

*Since v0.1.0*

---

#### `degrees`

```ntnt
degrees(x: Number) -> Float
```

Convert an angle from radians to degrees.

Multiplies x by 180/PI to convert radians to degrees.

**Parameters:**

- `x` — The angle in radians.

**Returns:** The angle in degrees as a Float.

**Examples:**

```ntnt
degrees(PI)  // => 180.0  // Pi radians is 180 degrees
degrees(0)  // => 0.0  // Zero radians is zero degrees
```

**Errors:**

- **TypeError**: degrees() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `radians`, `sin`, `cos`, `tan`, `PI`

*Since v0.1.0*

---

#### `exp`

```ntnt
exp(x: Number) -> Float
```

Compute e raised to the power of x.

Returns e^x where e is Euler's number (~2.71828).

**Parameters:**

- `x` — The exponent.

**Returns:** e^x as a Float.

**Examples:**

```ntnt
exp(0)  // => 1.0  // e to the zero
exp(1)  // => 2.718281828459045  // e to the one
```

**Errors:**

- **TypeError**: exp() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `exp2`, `log`, `E`

*Since v0.1.0*

---

#### `exp2`

```ntnt
exp2(x: Number) -> Float
```

Compute 2 raised to the power of x.

Returns 2^x.

**Parameters:**

- `x` — The exponent.

**Returns:** 2^x as a Float.

**Examples:**

```ntnt
exp2(0)  // => 1.0  // 2 to the zero
exp2(3)  // => 8.0  // 2 to the three
exp2(10)  // => 1024.0  // 2 to the ten
```

**Errors:**

- **TypeError**: exp2() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `exp`, `log2`

*Since v0.1.0*

---

#### `hypot`

```ntnt
hypot(x: Number, y: Number) -> Float
```

Compute the Euclidean distance sqrt(x^2 + y^2).

Returns the length of the hypotenuse of a right triangle with legs x and y, computed in a numerically stable way.

**Parameters:**

- `x` — The first leg.
- `y` — The second leg.

**Returns:** sqrt(x^2 + y^2) as a Float.

**Examples:**

```ntnt
hypot(3, 4)  // => 5.0  // Classic 3-4-5 triangle
hypot(5, 12)  // => 13.0  // 5-12-13 triangle
```

**Errors:**

- **TypeError**: hypot() requires numbers — *Fix: Pass Int or Float arguments*

**See also:** `cbrt`, `atan2`

*Since v0.1.0*

---

#### `is_finite`

```ntnt
is_finite(x: Number) -> Bool
```

Check whether a numeric value is finite (not NaN and not infinite).

Returns true if x is a finite number (neither NaN nor infinity), false otherwise. Integers always return true.

**Parameters:**

- `x` — The number to check.

**Returns:** true if x is finite, false otherwise.

**Examples:**

```ntnt
is_finite(42)  // => true  // Integers are always finite
is_finite(3.14)  // => true  // Normal floats are finite
```

**Errors:**

- **TypeError**: is_finite() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `is_nan`, `is_infinite`

*Since v0.1.0*

---

#### `is_infinite`

```ntnt
is_infinite(x: Number) -> Bool
```

Check whether a numeric value is positive or negative infinity.

Returns true if x is positive or negative infinity, false otherwise. Integers always return false.

**Parameters:**

- `x` — The number to check.

**Returns:** true if x is infinite, false otherwise.

**Examples:**

```ntnt
is_infinite(0.0)  // => false  // Zero is not infinite
is_infinite(1)  // => false  // Integers are never infinite
```

**Errors:**

- **TypeError**: is_infinite() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `is_nan`, `is_finite`, `INFINITY`, `NEG_INFINITY`

*Since v0.1.0*

---

#### `is_nan`

```ntnt
is_nan(x: Number) -> Bool
```

Check whether a numeric value is NaN (Not a Number).

Returns true if x is the special NaN floating-point value, false otherwise. Integers always return false.

**Parameters:**

- `x` — The number to check.

**Returns:** true if x is NaN, false otherwise.

**Examples:**

```ntnt
is_nan(0.0)  // => false  // Zero is not NaN
is_nan(1)  // => false  // Integers are never NaN
```

**Errors:**

- **TypeError**: is_nan() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `is_infinite`, `is_finite`

*Since v0.1.0*

---

#### `log`

```ntnt
log(x: Number) -> Float
```

Compute the natural logarithm (base e) of a value.

Returns ln(x). The input must be a positive number; zero or negative values produce a RuntimeError.

**Parameters:**

- `x` — A positive number.

**Returns:** The natural logarithm of x as a Float.

**Examples:**

```ntnt
log(1)  // => 0.0  // Natural log of one
log(E)  // => 1.0  // Natural log of e
```

**Errors:**

- **TypeError**: log() requires a number — *Fix: Pass an Int or Float argument*
- **RuntimeError**: log() requires positive number — *Fix: Ensure the argument is greater than zero*

**See also:** `log10`, `log2`, `exp`

*Since v0.1.0*

---

#### `log10`

```ntnt
log10(x: Number) -> Float
```

Compute the base-10 logarithm of a value.

Returns log10(x). The input must be a positive number; zero or negative values produce a RuntimeError.

**Parameters:**

- `x` — A positive number.

**Returns:** The base-10 logarithm of x as a Float.

**Examples:**

```ntnt
log10(1)  // => 0.0  // Log base 10 of one
log10(100)  // => 2.0  // Log base 10 of one hundred
```

**Errors:**

- **TypeError**: log10() requires a number — *Fix: Pass an Int or Float argument*
- **RuntimeError**: log10() requires positive number — *Fix: Ensure the argument is greater than zero*

**See also:** `log`, `log2`, `exp`

*Since v0.1.0*

---

#### `log2`

```ntnt
log2(x: Number) -> Float
```

Compute the base-2 logarithm of a value.

Returns log2(x). The input must be a positive number; zero or negative values produce a RuntimeError.

**Parameters:**

- `x` — A positive number.

**Returns:** The base-2 logarithm of x as a Float.

**Examples:**

```ntnt
log2(1)  // => 0.0  // Log base 2 of one
log2(8)  // => 3.0  // Log base 2 of eight
```

**Errors:**

- **TypeError**: log2() requires a number — *Fix: Pass an Int or Float argument*
- **RuntimeError**: log2() requires positive number — *Fix: Ensure the argument is greater than zero*

**See also:** `log`, `log10`, `exp2`

*Since v0.1.0*

---

#### `radians`

```ntnt
radians(x: Number) -> Float
```

Convert an angle from degrees to radians.

Multiplies x by PI/180 to convert degrees to radians.

**Parameters:**

- `x` — The angle in degrees.

**Returns:** The angle in radians as a Float.

**Examples:**

```ntnt
radians(180)  // => 3.141592653589793  // 180 degrees is pi radians
radians(0)  // => 0.0  // Zero degrees is zero radians
```

**Errors:**

- **TypeError**: radians() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `degrees`, `sin`, `cos`, `tan`, `PI`

*Since v0.1.0*

---

#### `random`

```ntnt
random() -> Float
```

Generate a random floating-point number in [0, 1).

Returns a uniformly distributed random Float greater than or equal to 0.0 and strictly less than 1.0.

**Returns:** A random Float in [0, 1).

**Examples:**

```ntnt
random()  // => 0.42  // Returns a random float (value varies)
```

**See also:** `random_int`, `random_range`

*Since v0.1.0*

---

#### `random_int`

```ntnt
random_int(min: Int, max: Int) -> Int
```

Generate a random integer in the inclusive range [min, max].

Returns a uniformly distributed random integer between min and max, inclusive on both ends. min must be less than or equal to max.

**Parameters:**

- `min` — The lower bound (inclusive).
- `max` — The upper bound (inclusive).

**Returns:** A random Int in [min, max].

**Examples:**

```ntnt
random_int(1, 6)  // => 3  // Simulates a dice roll (value varies)
```

**Errors:**

- **TypeError**: random_int() requires integers — *Fix: Pass Int arguments, not Float*
- **RuntimeError**: random_int() min must be <= max — *Fix: Ensure the first argument is less than or equal to the second*

**See also:** `random`, `random_range`

*Since v0.1.0*

---

#### `random_range`

```ntnt
random_range(min: Number, max: Number) -> Float
```

Generate a random float in the half-open range [min, max).

Returns a uniformly distributed random Float greater than or equal to min and strictly less than max. min must be less than or equal to max. Equal bounds return that number.

**Parameters:**

- `min` — The lower bound (inclusive).
- `max` — The upper bound (exclusive).

**Returns:** A random Float in [min, max).

**Examples:**

```ntnt
random_range(0.0, 10.0)  // => 4.2  // Random float between 0 and 10 (value varies)
```

**Errors:**

- **TypeError**: random_range() requires numbers — *Fix: Pass Int or Float arguments*
- **RuntimeError**: random_range() min must be <= max — *Fix: Ensure the first argument is less than or equal to the second*
- **RuntimeError**: random_range() bounds must be finite and less than 1.8e308 apart — *Fix: Don't pass infinity or NaN*

**See also:** `random`, `random_int`

*Since v0.1.0*

---

#### `sin`

```ntnt
sin(x: Number) -> Float
```

Compute the sine of an angle in radians.

Returns the sine of the given angle. Accepts Int or Float.

**Parameters:**

- `x` — The angle in radians.

**Returns:** The sine of x as a Float.

**Examples:**

```ntnt
sin(0)  // => 0.0  // Sine of zero
sin(PI / 2)  // => 1.0  // Sine of pi/2
```

**Errors:**

- **TypeError**: sin() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `cos`, `tan`, `asin`, `sinh`, `degrees`, `radians`

*Since v0.1.0*

---

#### `sinh`

```ntnt
sinh(x: Number) -> Float
```

Compute the hyperbolic sine of a value.

Returns the hyperbolic sine of x. Accepts Int or Float.

**Parameters:**

- `x` — The input value.

**Returns:** The hyperbolic sine of x as a Float.

**Examples:**

```ntnt
sinh(0)  // => 0.0  // Hyperbolic sine of zero
sinh(1)  // => 1.1752011936438014  // Hyperbolic sine of one
```

**Errors:**

- **TypeError**: sinh() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `cosh`, `tanh`, `sin`

*Since v0.1.0*

---

#### `tan`

```ntnt
tan(x: Number) -> Float
```

Compute the tangent of an angle in radians.

Returns the tangent of the given angle. Accepts Int or Float.

**Parameters:**

- `x` — The angle in radians.

**Returns:** The tangent of x as a Float.

**Examples:**

```ntnt
tan(0)  // => 0.0  // Tangent of zero
```

**Errors:**

- **TypeError**: tan() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `sin`, `cos`, `atan`, `atan2`, `tanh`, `degrees`, `radians`

*Since v0.1.0*

---

#### `tanh`

```ntnt
tanh(x: Number) -> Float
```

Compute the hyperbolic tangent of a value.

Returns the hyperbolic tangent of x. Accepts Int or Float.

**Parameters:**

- `x` — The input value.

**Returns:** The hyperbolic tangent of x as a Float.

**Examples:**

```ntnt
tanh(0)  // => 0.0  // Hyperbolic tangent of zero
tanh(1)  // => 0.7615941559557649  // Hyperbolic tangent of one
```

**Errors:**

- **TypeError**: tanh() requires a number — *Fix: Pass an Int or Float argument*

**See also:** `sinh`, `cosh`, `tan`

*Since v0.1.0*

---

## std/net

Safe network primitives: IPAM-grade CIDR math and reachability probes

```ntnt
import { ping_open, ping_probe, ping_close } from "std/net"
```

### Functions

| Function | Description |
|----------|-------------|
| [`dns_lookup`](#dns_lookup) | Looks up DNS records for a name. Supports A, AAAA, ANAME, CAA, CDNSKEY, CDS, CNAME, CSYNC, DNSKEY, DS, HINFO, HTTPS, KEY, MX, NAPTR, NS, NSEC, NSEC3, NSEC3PARAM, NULL, OPENPGPKEY, PTR, RRSIG, SIG, SOA, SRV, SSHFP, SVCB, TLSA, and TXT records. No-answer DNS responses return Ok([]); invalid input and resolver/system failures return Err(String). Optional start_deadline_ms (UTC epoch milliseconds) and start_monotonic_deadline_ms (std/time monotonic_now process-origin milliseconds) are nonnegative Ints or None. Either expired clock denies the first UDP send or TCP connect after socket setup, returning Err("start_deadline_expired") only when no earlier contact was possible. A first in-budget contact commits the lookup; replies, retries and TCP fallback may complete later under timeout_ms. Local/cached answers need no transmission. These userspace syscall checks cannot guarantee NIC wire-time against preemption. |
| [`dns_reverse`](#dns_reverse) | Performs a reverse DNS/PTR lookup for an IPv4 or IPv6 address. No-answer DNS responses return Ok([]); invalid input and resolver/system failures return Err(String). |
| [`ip_parse`](#ip_parse) | Parses an IPv4/IPv6 address or CIDR and returns canonical IPAM fields. |
| [`ip_range_to_cidrs`](#ip_range_to_cidrs) | Converts an inclusive IPv4/IPv6 range into the minimal CIDR cover. |
| [`net_capabilities`](#net_capabilities) | Reports which network probe capabilities are available to the current process without sending any traffic. The ICMP flags reflect whether the probe socket setup that ping() uses (create, configure, connect to loopback) succeeds: datagram ICMP is unprivileged where the OS allows it, raw ICMP usually requires elevated privileges (e.g. CAP_NET_RAW). ping is true when any ICMP echo path is available; traceroute is true when a raw ICMP path is available for either family (traceroute requires raw sockets). These are convenience aggregates: a caller targeting a specific family should check the per-family flags (e.g. icmpv6_raw), since a host may resolve only to a family whose raw socket is unavailable — in that case the probe call still returns a clear Err. traceroute_udp and traceroute_tcp are reported true only on Linux, where their probe send and reply handling are validated; traceroute_tcp also requires a raw TCP socket. ICMP traceroute remains cross-platform. |
| [`ping`](#ping) | Performs an ICMP ping using native sockets (unprivileged datagram ICMP when available, raw ICMP as fallback). Unreachable targets return Ok with failed attempts; missing socket permissions and resolver/system failures return Err(String). Apps that want TCP port checks should use tcp_connect(); high-level reachability checks can use reachable(). Optional start_deadline_ms (UTC epoch milliseconds) and start_monotonic_deadline_ms (std/time monotonic_now process-origin milliseconds) are independently optional nonnegative Ints; absent/None preserves behavior. Both supplied clocks must remain before their deadline immediately before the first socket send, after resolution, policy, socket and packet setup; expiry returns Err("start_deadline_expired") without an attempted send. Malformed fields fail closed. The first attempted send commits the sample: requested later packets may continue after expiry, still bounded by timeout_ms. This userspace syscall check cannot guarantee NIC wire-time against preemption. |
| [`ping_close`](#ping_close) | Idempotently close all aliases and release descriptor/capacity, including expired handles. Cancels an active probe; sends are nonblocking, receives use short kernel-woken waits. Close never waits for the full probe deadline, and releases capacity before returning. Cleanup normally completes within 50 ms, subject to OS/thread scheduling; probe cancellation is observed at the next bounded 5 ms receive checkpoint (OS timeout rounding may apply). No descriptor duplication or unsafe reuse; no sleep polling is added to RTT. |
| [`ping_open`](#ping_open) | Open a process-local native IPv4/IPv6 ICMP session without sending. Pins the first resolver address after applying policy to every resolved address. Setup failure returns Err; no address fallback or automatic reopen. Options: idle_timeout_ms (1000..86400000, default 60000), allow_private (Bool). Private targets also require NTNT_NET_ALLOW_PRIVATE=1. Other options are rejected. At most 128 live/reserved sockets per process. Datagram first, raw fallback; socket permissions depend on the platform (raw normally requires CAP_NET_RAW). Aliases share state; handles cannot be forged, serialized, or transferred to tasks/channels/jobs. Open inside the owning task/worker. Normal, Worker and Job modes are supported; HotReload and UnitTest/native assertion execution are explicitly denied. Unused retained aliases expire with at most one second cleanup lag, subject to scheduling. Owner teardown, runtime shutdown, last-handle drop and fatal backend errors close sockets. |
| [`ping_probe`](#ping_probe) | Send exactly one echo on the same socket; one in-flight operation per handle. Whole-operation timeout is 50..30000 ms (default 1000); no retries. Result fields: status (reply/timeout/target_error), probe_id (logical counter), seq (16-bit wire sequence), target_addr, reachable; from, ttl, latency_ms and error are present only when applicable. Non-replies never contain latency_ms. RTT uses a monotonic clock, excluding DNS/setup/idle time. Full payload correlation rejects late/duplicate packets across rollover; truncated error quotes are ignored. Kernel errors without generation proof return backend Err and invalidate the handle. Completion (including timeout/target_error) renews idle lease; in-flight probes do not expire. Entry checks expiry atomically; invalid/busy calls do not renew it. Fatal errors close. |
| [`port_scan`](#port_scan) | Performs a bounded TCP scan of explicit ports for one host. Only explicit port arrays are accepted; ranges are intentionally not expanded. Results are sorted by port. |
| [`reachable`](#reachable) | Performs a high-level reachability check using ICMP plus TCP ports 80 and 443 by default. Caller-provided tcp_ports add extra explicit TCP ports. The result records the method that established reachability without pretending TCP is ping. |
| [`subnet_contains`](#subnet_contains) | Returns true when the parent CIDR contains the entire child address or subnet. |
| [`subnet_overlaps`](#subnet_overlaps) | Returns true when two IPv4 or IPv6 CIDRs overlap. |
| [`subnet_split`](#subnet_split) | Splits a CIDR into child subnets with a longer prefix, enforcing result caps. |
| [`subnet_summarize`](#subnet_summarize) | Summarizes adjacent or overlapping CIDRs into the shortest equivalent route list. |
| [`subnet_supernet`](#subnet_supernet) | Returns the parent/supernet of a CIDR. Defaults to one bit shorter. |
| [`tcp_accept`](#tcp_accept) | Accept one independent native stream or return timeout; Normal mode only. |
| [`tcp_close`](#tcp_close) | Close a native socket and release capacity; Normal mode only. |
| [`tcp_connect`](#tcp_connect) | Performs a bounded TCP connect probe to one explicit port. Closed, refused, or timed-out ports return Ok(map { "connected": false, ... }); invalid input, policy denial, and resolver/system failures return Err(String). |
| [`tcp_listen`](#tcp_listen) | Bind a native TCP listener; Normal mode only. Default literal host is 127.0.0.1. |
| [`tcp_local_addr`](#tcp_local_addr) | Inspect the actual local bound address as {host, port}; Normal mode only. |
| [`tcp_peer_addr`](#tcp_peer_addr) | Inspect accepted peer address as {host, port}; Normal mode only. |
| [`tcp_read`](#tcp_read) | Read one bounded raw-byte chunk, with EOF distinct from timeout; Normal mode only. |
| [`tcp_read_exact`](#tcp_read_exact) | Read exactly count positive bytes within the reader cap, preserving overread for later calls. Synchronous TcpServer capability; same-owner concurrent operations return busy. Available only in Normal mode; native Intent observers are denied before side effects. Timeout defaults to 5000ms, range 1..60000, covering the whole call even with continuous progress. Timeout, EOF, oversize and I/O errors preserve buffered bytes and report buffered_bytes; retry a smaller exact read to drain. Invalid arguments never consume bytes. Already-complete buffered frames may succeed after peer EOF. Aggregate 16 MiB covers reserved reader buffers and active matcher/output construction, not caller-retained arrays. Explicit close, last-reader Drop, fatal write failure and runtime shutdown release shared socket and framing state. JSON/task/channel transfer is rejected; use explicit close to release resources retained by closure cycles. |
| [`tcp_read_until`](#tcp_read_until) | Read through and include a nonempty UTF-8 or checked binary delimiter, using linear matching only within max_bytes. Delimiter length <= max_bytes <= reader cap. Synchronous TcpServer capability; same-owner concurrent operations return busy. Available only in Normal mode; native Intent observers are denied before side effects. Timeout defaults to 5000ms, range 1..60000, covering the whole call even with continuous progress. Timeout, EOF, oversize and I/O errors preserve buffered bytes and report buffered_bytes; retry a smaller exact read to drain. Invalid arguments never consume bytes. Already-complete buffered frames may succeed after peer EOF. Aggregate 16 MiB covers reserved reader buffers and active matcher/output construction, not caller-retained arrays. Explicit close, last-reader Drop, fatal write failure and runtime shutdown release shared socket and framing state. JSON/task/channel transfer is rejected; use explicit close to release resources retained by closure cycles. |
| [`tcp_reader`](#tcp_reader) | Attach exclusive read ownership to the existing socket. max_buffer_bytes: 1..65536 (default65536). Raw reads and second readers then fail. Last reader alias Drop closes the shared socket; there is no detach operation. Synchronous TcpServer capability; same-owner concurrent operations return busy. Available only in Normal mode; native Intent observers are denied before side effects. Invalid options or capacity failure leave the stream unattached. Aggregate 16 MiB covers reserved reader buffers and active matcher/output construction, not caller-retained arrays. Explicit close, last-reader Drop, fatal write failure and runtime shutdown release shared socket and framing state. JSON/task/channel transfer is rejected; use explicit close to release resources retained by closure cycles. |
| [`tcp_shutdown`](#tcp_shutdown) | Shut down a stream direction without releasing its descriptor; Normal mode only. |
| [`tcp_write`](#tcp_write) | Write all input bytes or invalidate the stream; Normal mode only. |
| [`tls_info`](#tls_info) | Opens a bounded TLS connection and returns certificate metadata. Validation failures still return Ok(map { "valid": false, ... }) when a certificate is available. Trust uses the host CA store (or SSL_CERT_FILE / SSL_CERT_DIR), with no bundled fallback. Missing usable host roots return Err before target contact. Roots are cached at first TLS use; restart NTNT after updating the store or overrides. By default, prefers X25519MLKEM768 with compatible TLS 1.3 peers and still connects to classical-only peers. key_exchange_group is the group negotiated by this probe, or None when unavailable. It does not describe other connections. |
| [`traceroute`](#traceroute) | Traces the network path to a host using TTL-stepped native probes. The method option selects the probe protocol: "icmp" (default) sends echo requests, "udp" sends datagrams to an unused port (destination reached on ICMP Port Unreachable), and "tcp" sends SYNs to a real port (reached on SYN-ACK/RST — the variant most likely to traverse firewalls). All methods need a raw ICMP socket for intermediate hops (usually CAP_NET_RAW; Docker: cap_add: [NET_RAW]). "icmp" is cross-platform; "udp" and "tcp" are Linux-only ("tcp" additionally needs a raw TCP socket). When the required capability is missing it returns Err(String) rather than degrading — check net_capabilities() (traceroute / traceroute_udp / traceroute_tcp) before probing. Each hop reports the responding router, latency, or a timeout; the trace stops at the destination, on a terminal ICMP error, or at max_hops. |

#### `dns_lookup`

```ntnt
dns_lookup(name: String, record_type?: String, opts?: Map) -> Result<Array<Map>, String>
```

Looks up DNS records for a name. Supports A, AAAA, ANAME, CAA, CDNSKEY, CDS, CNAME, CSYNC, DNSKEY, DS, HINFO, HTTPS, KEY, MX, NAPTR, NS, NSEC, NSEC3, NSEC3PARAM, NULL, OPENPGPKEY, PTR, RRSIG, SIG, SOA, SRV, SSHFP, SVCB, TLSA, and TXT records. No-answer DNS responses return Ok([]); invalid input and resolver/system failures return Err(String). Optional start_deadline_ms (UTC epoch milliseconds) and start_monotonic_deadline_ms (std/time monotonic_now process-origin milliseconds) are nonnegative Ints or None. Either expired clock denies the first UDP send or TCP connect after socket setup, returning Err("start_deadline_expired") only when no earlier contact was possible. A first in-budget contact commits the lookup; replies, retries and TCP fallback may complete later under timeout_ms. Local/cached answers need no transmission. These userspace syscall checks cannot guarantee NIC wire-time against preemption.

**Parameters:**

- `name` — DNS name to query
- `record_type` — Optional supported DNS record type. Defaults to A.
- `opts` — Optional map with timeout_ms, retries (Int 0..2, default 1 preserves the initial request plus one retry), start_deadline_ms, and start_monotonic_deadline_ms. When passing opts, include an explicit record_type such as "A".

**Returns:** Result containing an array of records with actual returned type, name, value, and ttl

**Examples:**

```ntnt
dns_lookup("example.com", "A")  // Look up IPv4 DNS records
```

*Since v0.4.10*

---

#### `dns_reverse`

```ntnt
dns_reverse(ip: String, opts?: Map) -> Result<Array<String>, String>
```

Performs a reverse DNS/PTR lookup for an IPv4 or IPv6 address. No-answer DNS responses return Ok([]); invalid input and resolver/system failures return Err(String).

**Parameters:**

- `ip` — IPv4 or IPv6 address
- `opts` — Optional map with timeout_ms

**Returns:** Result containing zero or more PTR hostnames

**Examples:**

```ntnt
dns_reverse("8.8.8.8")  // Look up PTR hostnames for an IP address
```

*Since v0.4.10*

---

#### `ip_parse`

```ntnt
ip_parse(ip_or_cidr: String) -> Result<Map, String>
```

Parses an IPv4/IPv6 address or CIDR and returns canonical IPAM fields.

**Parameters:**

- `ip_or_cidr` — Address or CIDR string, e.g. "192.168.1.0/24" or "2001:db8::/64"

**Returns:** Result containing a map of canonical fields and classification booleans

**Examples:**

```ntnt
ip_parse("192.168.1.0/24")  // Parse an IPv4 subnet
```

*Since v0.4.10*

---

#### `ip_range_to_cidrs`

```ntnt
ip_range_to_cidrs(start_ip: String, end_ip: String) -> Result<Array<String>, String>
```

Converts an inclusive IPv4/IPv6 range into the minimal CIDR cover.

*Since v0.4.10*

---

#### `net_capabilities`

```ntnt
net_capabilities() -> Map
```

Reports which network probe capabilities are available to the current process without sending any traffic. The ICMP flags reflect whether the probe socket setup that ping() uses (create, configure, connect to loopback) succeeds: datagram ICMP is unprivileged where the OS allows it, raw ICMP usually requires elevated privileges (e.g. CAP_NET_RAW). ping is true when any ICMP echo path is available; traceroute is true when a raw ICMP path is available for either family (traceroute requires raw sockets). These are convenience aggregates: a caller targeting a specific family should check the per-family flags (e.g. icmpv6_raw), since a host may resolve only to a family whose raw socket is unavailable — in that case the probe call still returns a clear Err. traceroute_udp and traceroute_tcp are reported true only on Linux, where their probe send and reply handling are validated; traceroute_tcp also requires a raw TCP socket. ICMP traceroute remains cross-platform.

**Returns:** Map with ping, traceroute, traceroute_udp, traceroute_tcp, icmpv4_datagram, icmpv4_raw, icmpv6_datagram, icmpv6_raw, and tcp booleans

**Examples:**

```ntnt
net_capabilities()  // Check whether ping() and traceroute() can work before probing
```

*Since v0.4.10*

---

#### `ping`

```ntnt
ping(host: String, opts?: Map) -> Result<Map, String>
```

Performs an ICMP ping using native sockets (unprivileged datagram ICMP when available, raw ICMP as fallback). Unreachable targets return Ok with failed attempts; missing socket permissions and resolver/system failures return Err(String). Apps that want TCP port checks should use tcp_connect(); high-level reachability checks can use reachable(). Optional start_deadline_ms (UTC epoch milliseconds) and start_monotonic_deadline_ms (std/time monotonic_now process-origin milliseconds) are independently optional nonnegative Ints; absent/None preserves behavior. Both supplied clocks must remain before their deadline immediately before the first socket send, after resolution, policy, socket and packet setup; expiry returns Err("start_deadline_expired") without an attempted send. Malformed fields fail closed. The first attempted send commits the sample: requested later packets may continue after expiry, still bounded by timeout_ms. This userspace syscall check cannot guarantee NIC wire-time against preemption.

**Parameters:**

- `host` — Hostname or IP address to resolve and probe
- `opts` — Optional map with count (default 1, max 10), timeout_ms (default 2000), interval_ms (default 0, max 5000), allow_private, start_deadline_ms, and start_monotonic_deadline_ms

**Returns:** Result containing reachability status, latency summary, and per-attempt results

**Examples:**

```ntnt
ping("example.com", map { "count": 3 })  // Send three ICMP echo requests
```

*Since v0.4.10*

---

#### `ping_close`

```ntnt
ping_close(handle: ProbeHandle) -> Result<Unit, String>
```

Idempotently close all aliases and release descriptor/capacity, including expired handles. Cancels an active probe; sends are nonblocking, receives use short kernel-woken waits. Close never waits for the full probe deadline, and releases capacity before returning. Cleanup normally completes within 50 ms, subject to OS/thread scheduling; probe cancellation is observed at the next bounded 5 ms receive checkpoint (OS timeout rounding may apply). No descriptor duplication or unsafe reuse; no sleep polling is added to RTT.

**Parameters:**

- `handle` — Genuine handle belonging to this owner.

**Returns:** Ok(Unit), or invalid_argument/ownership Err. Closed/expired aliases succeed.

**Examples:**

```ntnt
ping_close(handle)  // Handle the Result; all aliases become inert
```

**See also:** `ping_open`, `ping_probe`

---

#### `ping_open`

```ntnt
ping_open(target: String, options?: Map<String, Any>) -> Result<ProbeHandle, String>
```

Open a process-local native IPv4/IPv6 ICMP session without sending. Pins the first resolver address after applying policy to every resolved address. Setup failure returns Err; no address fallback or automatic reopen. Options: idle_timeout_ms (1000..86400000, default 60000), allow_private (Bool). Private targets also require NTNT_NET_ALLOW_PRIVATE=1. Other options are rejected. At most 128 live/reserved sockets per process. Datagram first, raw fallback; socket permissions depend on the platform (raw normally requires CAP_NET_RAW). Aliases share state; handles cannot be forged, serialized, or transferred to tasks/channels/jobs. Open inside the owning task/worker. Normal, Worker and Job modes are supported; HotReload and UnitTest/native assertion execution are explicitly denied. Unused retained aliases expire with at most one second cleanup lag, subject to scheduling. Owner teardown, runtime shutdown, last-handle drop and fatal backend errors close sockets.

**Parameters:**

- `target` — Hostname or IP literal.
- `options` — Optional idle lease and private-target policy.

**Returns:** Opaque ProbeHandle or prefixed error (invalid_argument, policy, capacity, cancelled, backend).

**Examples:**

```ntnt
ping_open("1.1.1.1", map { "idle_timeout_ms": 120000 })  // Handle Result before probing; see examples/persistent-icmp.tnt
```

**See also:** `ping_probe`, `ping_close`, `ping`

---

#### `ping_probe`

```ntnt
ping_probe(handle: ProbeHandle, timeout_ms?: Int) -> Result<Map<String, Any>, String>
```

Send exactly one echo on the same socket; one in-flight operation per handle. Whole-operation timeout is 50..30000 ms (default 1000); no retries. Result fields: status (reply/timeout/target_error), probe_id (logical counter), seq (16-bit wire sequence), target_addr, reachable; from, ttl, latency_ms and error are present only when applicable. Non-replies never contain latency_ms. RTT uses a monotonic clock, excluding DNS/setup/idle time. Full payload correlation rejects late/duplicate packets across rollover; truncated error quotes are ignored. Kernel errors without generation proof return backend Err and invalidate the handle. Completion (including timeout/target_error) renews idle lease; in-flight probes do not expire. Entry checks expiry atomically; invalid/busy calls do not renew it. Fatal errors close.

**Parameters:**

- `handle` — Genuine handle belonging to this owner.
- `timeout_ms` — Optional bounded operation deadline.

**Returns:** Attempt map or prefixed error: invalid_argument, ownership, expired, closed, busy, cancelled, backend.

**Examples:**

```ntnt
ping_probe(handle, 1000)  // Handle Result and inspect status; timeout is a valid measurement
```

**See also:** `ping_open`, `ping_close`

---

#### `port_scan`

```ntnt
port_scan(host: String, ports: Array<Int>, opts?: Map) -> Result<Array<Map>, String>
```

Performs a bounded TCP scan of explicit ports for one host. Only explicit port arrays are accepted; ranges are intentionally not expanded. Results are sorted by port.

**Parameters:**

- `host` — Hostname or IP address to resolve and scan
- `ports` — Explicit array of TCP ports from 1 to 65535; duplicates are rejected
- `opts` — Optional map with timeout_ms (per port across resolved addresses), concurrency, and allow_private

**Returns:** Result containing one map per port with open, latency_ms, and reason fields

**Examples:**

```ntnt
port_scan("example.com", [80, 443], map { "timeout_ms": 500 })  // Scan explicit TCP ports
```

*Since v0.4.10*

---

#### `reachable`

```ntnt
reachable(host: String, opts?: Map) -> Result<Map, String>
```

Performs a high-level reachability check using ICMP plus TCP ports 80 and 443 by default. Caller-provided tcp_ports add extra explicit TCP ports. The result records the method that established reachability without pretending TCP is ping.

**Parameters:**

- `host` — Hostname or IP address to resolve and probe
- `opts` — Optional map with extra tcp_ports, timeout_ms (per TCP port across resolved addresses), count, interval_ms, and allow_private

**Returns:** Result containing reachability status, method used, fallback metadata, and attempt summary

**Examples:**

```ntnt
reachable("example.com", map { "tcp_ports": [8080], "count": 5 })  // Check ICMP plus TCP 80, 443, and 8080
```

*Since v0.4.10*

---

#### `subnet_contains`

```ntnt
subnet_contains(cidr: String, ip_or_cidr: String) -> Result<Bool, String>
```

Returns true when the parent CIDR contains the entire child address or subnet.

*Since v0.4.10*

---

#### `subnet_overlaps`

```ntnt
subnet_overlaps(a: String, b: String) -> Result<Bool, String>
```

Returns true when two IPv4 or IPv6 CIDRs overlap.

*Since v0.4.10*

---

#### `subnet_split`

```ntnt
subnet_split(cidr: String, new_prefix: Int, opts?: Map) -> Result<Array<String>, String>
```

Splits a CIDR into child subnets with a longer prefix, enforcing result caps.

*Since v0.4.10*

---

#### `subnet_summarize`

```ntnt
subnet_summarize(cidrs: Array<String>) -> Result<Array<String>, String>
```

Summarizes adjacent or overlapping CIDRs into the shortest equivalent route list.

*Since v0.4.10*

---

#### `subnet_supernet`

```ntnt
subnet_supernet(cidr: String, new_prefix?: Int) -> Result<String, String>
```

Returns the parent/supernet of a CIDR. Defaults to one bit shorter.

*Since v0.4.10*

---

#### `tcp_accept`

```ntnt
tcp_accept(listener: TcpListener, timeout_ms?: Int) -> Result<TcpStream, String>
```

Accept one independent native stream or return timeout; Normal mode only.

Nonblocking deadline loop; accepted sockets explicitly use nonblocking mode. Invalid arguments, closed sockets, capacity exhaustion and IO errors return Err. Concurrent operations on one owner return busy: rather than blocking on its lock.

**Parameters:**

- `listener` — Open native TcpListener.
- `timeout_ms` — Deadline in 1..60000 ms; default 5000.

**Examples:**

```ntnt
tcp_accept(listener, 10)  // Check Result and close owned sockets
```

*Since v0.5.4*

---

#### `tcp_close`

```ntnt
tcp_close(socket: TcpListener | TcpStream | TcpReader) -> Result<Unit, String>
```

Close a native socket and release capacity; Normal mode only.

Aliases observe closed state; listener close leaves accepted streams independent. Invalid arguments, closed sockets, capacity exhaustion and IO errors return Err. Concurrent operations on one owner return busy: rather than blocking on its lock.

**Parameters:**

- `socket` — Genuine TcpListener, TcpStream or TcpReader; close is idempotent for closed aliases.

**Examples:**

```ntnt
tcp_close(socket)  // Check Result and close owned sockets
```

*Since v0.5.4*

---

#### `tcp_connect`

```ntnt
tcp_connect(host: String, port: Int, opts?: Map) -> Result<Map, String>
```

Performs a bounded TCP connect probe to one explicit port. Closed, refused, or timed-out ports return Ok(map { "connected": false, ... }); invalid input, policy denial, and resolver/system failures return Err(String).

**Parameters:**

- `host` — Hostname or IP address to resolve and probe
- `port` — TCP port from 1 to 65535
- `opts` — Optional map with timeout_ms, count, interval_ms, and allow_private

**Returns:** Result containing connection status, latency summary, and per-attempt results

**Examples:**

```ntnt
tcp_connect("example.com", 443)  // Check whether TCP 443 accepts connections
```

*Since v0.4.10*

---

#### `tcp_listen`

```ntnt
tcp_listen(port: Int, options?: Map<String, Any>) -> Result<TcpListener, String>
```

Bind a native TCP listener; Normal mode only. Default literal host is 127.0.0.1.

At most 128 live/reserved sockets and 16 MiB transient IO buffers per process. No outgoing-connect authority. Handles alias identity and cannot transfer through tasks/channels or JSON. Invalid arguments, closed sockets, capacity exhaustion and IO errors return Err. Concurrent operations on one owner return busy: rather than blocking on its lock.

**Parameters:**

- `port` — Integer 0..65535; 0 selects an ephemeral port.
- `options` — Optional map containing only host (literal IPv4/IPv6); explicit exposed hosts deliberately widen access.

**Examples:**

```ntnt
tcp_listen(0)  // Check Result and close owned sockets
```

*Since v0.5.4*

---

#### `tcp_local_addr`

```ntnt
tcp_local_addr(socket: TcpListener | TcpStream | TcpReader) -> Result<Map<String, Any>, String>
```

Inspect the actual local bound address as {host, port}; Normal mode only.

Port 0 reports the OS-assigned port. Closing after a bind checks availability, not future reservation. Invalid arguments, closed sockets, capacity exhaustion and IO errors return Err. Concurrent operations on one owner return busy: rather than blocking on its lock.

**Parameters:**

- `socket` — Genuine open TcpListener, TcpStream or TcpReader.

**Examples:**

```ntnt
tcp_local_addr(socket)  // Check Result and close owned sockets
```

*Since v0.5.4*

---

#### `tcp_peer_addr`

```ntnt
tcp_peer_addr(stream: TcpStream) -> Result<Map<String, Any>, String>
```

Inspect accepted peer address as {host, port}; Normal mode only.

Invalid arguments, closed sockets, capacity exhaustion and IO errors return Err. Concurrent operations on one owner return busy: rather than blocking on its lock.

**Parameters:**

- `stream` — Genuine open TcpStream.

**Examples:**

```ntnt
tcp_peer_addr(socket)  // Check Result and close owned sockets
```

*Since v0.5.4*

---

#### `tcp_read`

```ntnt
tcp_read(stream: TcpStream, max_bytes: Int, timeout_ms?: Int) -> Result<Array<Int>?, String>
```

Read one bounded raw-byte chunk, with EOF distinct from timeout; Normal mode only.

Returns Ok(Some(nonempty bytes)), Ok(None) at EOF, or Err(timeout: ...). Transient budget includes byte buffer and Value-array storage, not caller-retained arrays. Invalid arguments, closed sockets, capacity exhaustion and IO errors return Err. Concurrent operations on one owner return busy: rather than blocking on its lock.

**Parameters:**

- `stream` — Open native TcpStream.
- `max_bytes` — Integer 1..65536; no retained read-ahead.
- `timeout_ms` — Deadline in 1..60000 ms; default 5000.

**Examples:**

```ntnt
tcp_read(stream, 1024, 10)  // Check Result and close owned sockets
```

*Since v0.5.4*

---

#### `tcp_read_exact`

```ntnt
tcp_read_exact(reader: TcpReader, count: Int, timeout_ms?: Int) -> Result<Array<Int>, String>
```

Read exactly count positive bytes within the reader cap, preserving overread for later calls. Synchronous TcpServer capability; same-owner concurrent operations return busy. Available only in Normal mode; native Intent observers are denied before side effects. Timeout defaults to 5000ms, range 1..60000, covering the whole call even with continuous progress. Timeout, EOF, oversize and I/O errors preserve buffered bytes and report buffered_bytes; retry a smaller exact read to drain. Invalid arguments never consume bytes. Already-complete buffered frames may succeed after peer EOF. Aggregate 16 MiB covers reserved reader buffers and active matcher/output construction, not caller-retained arrays. Explicit close, last-reader Drop, fatal write failure and runtime shutdown release shared socket and framing state. JSON/task/channel transfer is rejected; use explicit close to release resources retained by closure cycles.

**Parameters:**

- `reader` — An open native TcpReader.
- `count` — Positive byte count within the reader buffer cap.
- `timeout_ms` — Optional whole-call timeout in 1..60000 milliseconds, default 5000.

**Examples:**

```ntnt
tcp_read_exact(reader, 4, 1000)  // Read exactly four bytes without losing overread
```

*Since v0.5.4*

---

#### `tcp_read_until`

```ntnt
tcp_read_until(reader: TcpReader, delimiter: String | Array<Int>, max_bytes: Int, timeout_ms?: Int) -> Result<Array<Int>, String>
```

Read through and include a nonempty UTF-8 or checked binary delimiter, using linear matching only within max_bytes. Delimiter length <= max_bytes <= reader cap. Synchronous TcpServer capability; same-owner concurrent operations return busy. Available only in Normal mode; native Intent observers are denied before side effects. Timeout defaults to 5000ms, range 1..60000, covering the whole call even with continuous progress. Timeout, EOF, oversize and I/O errors preserve buffered bytes and report buffered_bytes; retry a smaller exact read to drain. Invalid arguments never consume bytes. Already-complete buffered frames may succeed after peer EOF. Aggregate 16 MiB covers reserved reader buffers and active matcher/output construction, not caller-retained arrays. Explicit close, last-reader Drop, fatal write failure and runtime shutdown release shared socket and framing state. JSON/task/channel transfer is rejected; use explicit close to release resources retained by closure cycles.

**Parameters:**

- `reader` — An open native TcpReader.
- `delimiter` — Nonempty UTF-8 text or checked raw bytes, at most max_bytes long.
- `max_bytes` — Positive frame limit within the reader buffer cap.
- `timeout_ms` — Optional whole-call timeout in 1..60000 milliseconds, default 5000.

**Examples:**

```ntnt
tcp_read_until(reader, [13, 10], 4096, 1000)  // Read a binary CRLF-terminated frame including CRLF
```

*Since v0.5.4*

---

#### `tcp_reader`

```ntnt
tcp_reader(stream: TcpStream, options?: Map<String, Any>) -> Result<TcpReader, String>
```

Attach exclusive read ownership to the existing socket. max_buffer_bytes: 1..65536 (default65536). Raw reads and second readers then fail. Last reader alias Drop closes the shared socket; there is no detach operation. Synchronous TcpServer capability; same-owner concurrent operations return busy. Available only in Normal mode; native Intent observers are denied before side effects. Invalid options or capacity failure leave the stream unattached. Aggregate 16 MiB covers reserved reader buffers and active matcher/output construction, not caller-retained arrays. Explicit close, last-reader Drop, fatal write failure and runtime shutdown release shared socket and framing state. JSON/task/channel transfer is rejected; use explicit close to release resources retained by closure cycles.

**Parameters:**

- `stream` — An open native TcpStream without an attached reader.
- `options` — Optional max_buffer_bytes integer in 1..65536, default 65536.

**Examples:**

```ntnt
tcp_reader(stream, map { "max_buffer_bytes": 4096 })  // Attach exclusive buffered read ownership
```

**See also:** `tcp_read_exact`, `tcp_read_until`, `tcp_close`

*Since v0.5.4*

---

#### `tcp_shutdown`

```ntnt
tcp_shutdown(stream: TcpStream, how: String) -> Result<Unit, String>
```

Shut down a stream direction without releasing its descriptor; Normal mode only.

Subsequent writes after write shutdown return Err; close releases capacity. Invalid arguments, closed sockets, capacity exhaustion and IO errors return Err. Concurrent operations on one owner return busy: rather than blocking on its lock. An attached reader preserves buffered bytes on read/both shutdown and marks local EOF.

**Parameters:**

- `stream` — Genuine open TcpStream.
- `how` — Exactly read, write or both.

**Examples:**

```ntnt
tcp_shutdown(stream, "write")  // Check Result and close owned sockets
```

*Since v0.5.4*

---

#### `tcp_write`

```ntnt
tcp_write(stream: TcpStream, data: String | Array<Int>, timeout_ms?: Int) -> Result<Int, String>
```

Write all input bytes or invalidate the stream; Normal mode only.

Empty input returns 0. Failed attempted nonempty writes close the stream and report write_failed: stream_closed=true; bytes_written=N; never blindly replay an uncertain prefix. Invalid arguments, closed sockets, capacity exhaustion and IO errors return Err. Concurrent operations on one owner return busy: rather than blocking on its lock.

**Parameters:**

- `stream` — Open native TcpStream whose write side is not shut down.
- `data` — Exact UTF-8 String or integer bytes 0..255, at most 65536 bytes.
- `timeout_ms` — Deadline in 1..60000 ms; default 5000.

**Examples:**

```ntnt
tcp_write(stream, [0, 255], 10)  // Check Result and close owned sockets
```

*Since v0.5.4*

---

#### `tls_info`

```ntnt
tls_info(host: String, opts?: Map) -> Result<Map, String>
```

Opens a bounded TLS connection and returns certificate metadata. Validation failures still return Ok(map { "valid": false, ... }) when a certificate is available. Trust uses the host CA store (or SSL_CERT_FILE / SSL_CERT_DIR), with no bundled fallback. Missing usable host roots return Err before target contact. Roots are cached at first TLS use; restart NTNT after updating the store or overrides. By default, prefers X25519MLKEM768 with compatible TLS 1.3 peers and still connects to classical-only peers. key_exchange_group is the group negotiated by this probe, or None when unavailable. It does not describe other connections.

**Parameters:**

- `host` — Hostname or IP address to connect to
- `opts` — Optional map with port, timeout_ms, server_name, and allow_private

**Returns:** Result containing certificate metadata, protocol, cipher, key_exchange_group, and validation status

**Examples:**

```ntnt
tls_info("example.com")  // Inspect the HTTPS certificate for example.com
```

*Since v0.4.10*

---

#### `traceroute`

```ntnt
traceroute(host: String, opts?: Map) -> Result<Map, String>
```

Traces the network path to a host using TTL-stepped native probes. The method option selects the probe protocol: "icmp" (default) sends echo requests, "udp" sends datagrams to an unused port (destination reached on ICMP Port Unreachable), and "tcp" sends SYNs to a real port (reached on SYN-ACK/RST — the variant most likely to traverse firewalls). All methods need a raw ICMP socket for intermediate hops (usually CAP_NET_RAW; Docker: cap_add: [NET_RAW]). "icmp" is cross-platform; "udp" and "tcp" are Linux-only ("tcp" additionally needs a raw TCP socket). When the required capability is missing it returns Err(String) rather than degrading — check net_capabilities() (traceroute / traceroute_udp / traceroute_tcp) before probing. Each hop reports the responding router, latency, or a timeout; the trace stops at the destination, on a terminal ICMP error, or at max_hops.

**Parameters:**

- `host` — Hostname or IP address to resolve and trace
- `opts` — Optional map with method ("icmp"|"udp"|"tcp", default "icmp"), port (default TCP 80 / UDP 33434), max_hops (default 30, max 64), timeout_ms (default 8000, global budget), and allow_private

**Returns:** Result containing reached, target_addr, method, hop_count, and per-hop results

**Examples:**

```ntnt
traceroute("example.com", map { "method": "tcp", "port": 443 })  // TCP-SYN trace to example.com:443
```

*Since v0.4.10*

---

## std/netmon

Bounded network-monitoring protocols with opaque credentials and normalized results

```ntnt
import { snmp_get, snmp_walk } from "std/netmon"
```

### Functions

| Function | Description |
|----------|-------------|
| [`snmp_get`](#snmp_get) | Reads one bounded set of numeric OIDs from an SNMP agent. Slice 1 supports SNMPv2c only. The strict auth map must contain `version: "2c"` and a `community` Secret, normally returned by `require_secret()`; plaintext community strings are rejected. Unknown auth and option keys are rejected. SNMPv2c does not encrypt or authenticate its community or payload; use this slice only on trusted management networks or protected tunnels. |
| [`snmp_walk`](#snmp_walk) | Walks one numeric OID subtree with bounded SNMPv2c GETNEXT requests. The community must be an opaque Secret. SNMPv2c is plaintext; use a trusted management network or protected tunnel. Every call requires `NTNT_NETMON_ENABLE=1`; private targets also require the shared process opt-in and `allow_private: true`. |

#### `snmp_get`

```ntnt
snmp_get(target: String, auth: Map, oids: Array<String>, opts?: Map) -> Result<Map, String>
```

Reads one bounded set of numeric OIDs from an SNMP agent. Slice 1 supports SNMPv2c only. The strict auth map must contain `version: "2c"` and a `community` Secret, normally returned by `require_secret()`; plaintext community strings are rejected. Unknown auth and option keys are rejected. SNMPv2c does not encrypt or authenticate its community or payload; use this slice only on trusted management networks or protected tunnels.

`NTNT_NETMON_ENABLE=1` is required for every call. Slice 1 accepts literal IPv4 and IPv6 targets only, eliminating unbounded hostname resolution. Private/internal targets additionally require `NTNT_NET_ALLOW_PRIVATE=1` and `allow_private: true`; special-purpose targets remain denied. `timeout_ms` is one global budget across request encoding, UDP send/receive, and retries. Encoded requests are capped at 8 KiB; responses are capped at 8 KiB and must be complete, strict SNMPv2c BER with exactly the requested OIDs in order. Optional start_deadline_ms (UTC epoch milliseconds) and start_monotonic_deadline_ms (std/time monotonic_now process-origin milliseconds) are independently optional nonnegative Ints; absent/None preserves behavior. After packet/policy/socket setup, both supplied clocks are checked immediately before the first UDP send. Expiry returns exactly Err("start_deadline_expired") with no attempted send, without retry wrapping. Malformed guards fail closed. The first attempted send commits the sample; response/retry completion remains bounded by timeout_ms, not the start deadline. Use retries: 0 for one-shot probes. This is a userspace syscall boundary, not a NIC wire-time guarantee against preemption. These options apply only to snmp_get; snmp_walk rejects them.

**Parameters:**

- `target` — Literal IPv4 or IPv6 address without a port
- `auth` — Strict map with version (`"2c"`) and community (Secret)
- `oids` — One to 64 unique numeric OIDs
- `opts` — Optional strict map with port (default 161), timeout_ms (default 2000), retries (default 0, max 3), allow_private, start_deadline_ms, and start_monotonic_deadline_ms

**Returns:** Result containing target, checked address, port, version, duration_ms, attempts, and normalized values

**Examples:**

```ntnt
snmp_get("10.0.50.1", map { "version": "2c", "community": require_secret("SNMP_COMMUNITY") }, ["1.3.6.1.2.1.1.1.0"], map { "allow_private": true })  // Read sysDescr using an opaque community
```

**Errors:**

- **TypeError**: snmp_get() argument 1 must be String — *Fix: Pass an IPv4 or IPv6 literal*
- **RuntimeError**: std/netmon is disabled — *Fix: Set NTNT_NETMON_ENABLE=1 for the process*
- **RuntimeError**: snmp_get() auth.community must be Secret — *Fix: Load the community with std/secrets.require_secret()*

**See also:** `require_secret`, `net_capabilities`

*Since v0.5.2*

---

#### `snmp_walk`

```ntnt
snmp_walk(target: String, auth: Map, oid: String, opts?: Map) -> Result<Map, String>
```

Walks one numeric OID subtree with bounded SNMPv2c GETNEXT requests. The community must be an opaque Secret. SNMPv2c is plaintext; use a trusted management network or protected tunnel. Every call requires `NTNT_NETMON_ENABLE=1`; private targets also require the shared process opt-in and `allow_private: true`.

The closed options map accepts the common SNMP options plus `max_results` (default 256, hard maximum 2048) and `on_limit` (`"error"`, the default, or `"partial"`). One global deadline covers all cursors, retries, response validation, the mandatory limit look-ahead, normalization, and result construction. Requests and responses are capped at 8 KiB, cumulative received bytes at 8 MiB, and conservative normalized output at 4 MiB.

A successful map has exactly: `target: String`, `address: String`, `port: Int`, `version: String` (`"2c"`), `root_oid: String`, `duration_ms: Int`, `requests: Int`, `attempts: Int`, `complete: Bool`, `stop_reason: String`, and `values: Array<Map>`. Each value uses the same normalized `oid`, `type`, `value`, and optional `encoding` fields as `snmp_get`. `stop_reason` is one of `out_of_subtree`, `end_of_mib_view`, `no_such_object`, `no_such_instance`, or `max_results`. Only `max_results` has `complete: false`, and it is returned only when `on_limit: "partial"`; all transport, protocol, ordering, deadline, and byte-budget failures are `Err(String)` without prior-row telemetry.

**Parameters:**

- `target` — Literal IPv4 or IPv6 address without a port
- `auth` — Strict map with version (`"2c"`) and community (Secret)
- `oid` — Numeric root OID in dotted notation
- `opts` — Optional strict map with port, timeout_ms, retries, allow_private, max_results, and on_limit

**Returns:** Result whose Ok map has exactly target, address, port, version, root_oid, duration_ms, requests, attempts, complete, stop_reason, and values

**Examples:**

```ntnt
snmp_walk("10.0.50.1", map { "version": "2c", "community": require_secret("SNMP_COMMUNITY") }, "1.3.6.1.2.1.2.2", map { "allow_private": true, "max_results": 128 })  // Walk a bounded interface table
```

**Errors:**

- **RuntimeError**: std/netmon is disabled — *Fix: Set NTNT_NETMON_ENABLE=1 for the process*
- **RuntimeError**: snmp_walk() auth.community must be Secret — *Fix: Load it with std/secrets.require_secret()*

**See also:** `snmp_get`, `require_secret`, `net_capabilities`

*Since v0.5.3*

---

## std/path

File path manipulation and resolution

```ntnt
import { join_path, join, dirname } from "std/path"
```

### Functions

| Function | Description |
|----------|-------------|
| [`basename`](#basename) | Returns the filename portion of a path. |
| [`dirname`](#dirname) | Returns the directory portion of a path. |
| [`extension`](#extension) | Returns the file extension without the leading dot. |
| [`is_absolute`](#is_absolute) | Returns true if the path is absolute. |
| [`is_relative`](#is_relative) | Returns true if the path is relative. |
| [`join`](#join) | Deprecated: use join_path() instead. Alias for backward compatibility. |
| [`join_path`](#join_path) | Joins path segments into a single path string. |
| [`normalize`](#normalize) | Cleans up `..` and `.` path components without touching the filesystem. |
| [`resolve`](#resolve) | Resolves a path to an absolute path using filesystem canonicalize. |
| [`resolve_missing`](#resolve_missing) | Resolve existing symlinks in order, allowing genuinely missing suffixes. |
| [`stem`](#stem) | Returns the filename without its extension. |
| [`with_extension`](#with_extension) | Returns the path with its extension changed to the given extension. |

#### `basename`

```ntnt
basename(path: String) -> Option<String>
```

Returns the filename portion of a path.

**Parameters:**

- `path` — The file path to extract the filename from

**Examples:**

```ntnt
basename("src/lib/main.tnt")  // => Some("main.tnt")  // Returns filename portion
```

**See also:** `dirname`, `extension`, `stem`, `join`

*Since v0.1.0*

---

#### `dirname`

```ntnt
dirname(path: String) -> Option<String>
```

Returns the directory portion of a path.

**Parameters:**

- `path` — The file path to extract the directory from

**Examples:**

```ntnt
dirname("src/lib/main.tnt")  // => Some("src/lib")  // Returns directory portion
```

**See also:** `basename`, `join`, `extension`, `stem`

*Since v0.1.0*

---

#### `extension`

```ntnt
extension(path: String) -> Option<String>
```

Returns the file extension without the leading dot.

**Parameters:**

- `path` — The file path to extract the extension from

**Examples:**

```ntnt
extension("main.tnt")  // => Some("tnt")  // Returns file extension without dot
```

**See also:** `stem`, `basename`, `with_extension`

*Since v0.1.0*

---

#### `is_absolute`

```ntnt
is_absolute(path: String) -> Bool
```

Returns true if the path is absolute.

**Parameters:**

- `path` — The file path to check

**Examples:**

```ntnt
is_absolute("/usr/bin")  // => true  // Absolute path starts with /
is_absolute("src/main.tnt")  // => false  // Relative path is not absolute
```

**See also:** `is_relative`

*Since v0.1.0*

---

#### `is_relative`

```ntnt
is_relative(path: String) -> Bool
```

Returns true if the path is relative.

**Parameters:**

- `path` — The file path to check

**Examples:**

```ntnt
is_relative("src/main.tnt")  // => true  // Relative path without leading /
is_relative("/usr/bin")  // => false  // Absolute path is not relative
```

**See also:** `is_absolute`

*Since v0.1.0*

---

#### `join`

```ntnt
join(parts: Array<String>) -> String
```

Deprecated: use join_path() instead. Alias for backward compatibility.

**Parameters:**

- `parts` — Array of path segments to join

**Examples:**

```ntnt
join(["src", "lib"])  // => "src/lib"  // Deprecated: use join_path()
```

**See also:** `join_path`

*Since v0.1.0*

---

#### `join_path`

```ntnt
join_path(parts: Array<String>) -> String
```

Joins path segments into a single path string.

Renamed from join() to avoid ambiguity with join() in std/string and std/url.

**Parameters:**

- `parts` — Array of path segments to join

**Examples:**

```ntnt
join_path(["src", "lib", "main.tnt"])  // => "src/lib/main.tnt"  // Joins path segments
```

**See also:** `dirname`, `basename`, `normalize`

*Since v0.4.0*

---

#### `normalize`

```ntnt
normalize(path: String) -> String
```

Cleans up `..` and `.` path components without touching the filesystem.

**Parameters:**

- `path` — The file path to normalize

**Examples:**

```ntnt
normalize("a/b/../c")  // => "a/c"  // Cleans up path components
```

**See also:** `join`, `resolve`, `dirname`

*Since v0.2.0*

---

#### `resolve`

```ntnt
resolve(path: String) -> Result<String, String>
```

Resolves a path to an absolute path using filesystem canonicalize.

**Parameters:**

- `path` — The file path to resolve

**Examples:**

```ntnt
resolve(".")  // => Ok("/Users/dev/project")  // Resolves current directory to absolute path
resolve("nonexistent")  // => Err("No such file or directory")  // Returns Err for missing path
```

**See also:** `is_absolute`, `normalize`

*Since v0.2.0*

---

#### `resolve_missing`

```ntnt
resolve_missing(path: String) -> Result<String, String>
```

Resolve existing symlinks in order, allowing genuinely missing suffixes.

Processes dotdot after symlinks; caps expansions at 40 and path data at 64 KiB. Errors on loops, non-directories, invalid prefixes, NUL and non-UTF-8 paths. Best-effort identity only; concurrent ancestor replacement is not prevented.

**Parameters:**

- `path` — Relative or absolute filesystem path.

**Examples:**

```ntnt
resolve_missing("new/output.bin")  // Resolve an unpublished destination
```

*Since v0.5.4*

---

#### `stem`

```ntnt
stem(path: String) -> Option<String>
```

Returns the filename without its extension.

**Parameters:**

- `path` — The file path to extract the stem from

**Examples:**

```ntnt
stem("main.tnt")  // => Some("main")  // Returns filename without extension
```

**See also:** `extension`, `basename`, `with_extension`

*Since v0.1.0*

---

#### `with_extension`

```ntnt
with_extension(path: String, ext: String) -> String
```

Returns the path with its extension changed to the given extension.

**Parameters:**

- `path` — The original file path
- `ext` — The new extension (without leading dot)

**Examples:**

```ntnt
with_extension("file.txt", "md")  // => "file.md"  // Changes file extension
```

**Errors:**

- **RuntimeError**: with_extension() extension must not contain a path separator — *Fix: Pass only the extension, such as md*

**See also:** `extension`, `stem`, `basename`

*Since v0.2.0*

---

## std/process

```ntnt
import { run, start, wait } from "std/process"
```

### Functions

| Function | Description |
|----------|-------------|
| [`kill`](#kill) | Force termination of a supervised process. |
| [`run`](#run) | Run a native program directly and wait for its bounded result. |
| [`start`](#start) | Start a supervised native process and return an opaque handle. The runtime monitors exit, timeout, and captured-output limits without caller polling. On Unix, the child leads a process group so timeout and shutdown also terminate descendants. start() accepts the same options as run(), but stdout/stderr default to inherit instead of capture. |
| [`terminate`](#terminate) | Request graceful termination of a supervised process. |
| [`try_wait`](#try_wait) | Inspect a supervised process without blocking. |
| [`wait`](#wait) | Wait for a supervised process and return its cached final result. The runtime retains at most 64 terminal handles and 64 MiB of terminal output; older handles return an invalid-handle error after eviction. |

#### `kill`

```ntnt
kill(process: Process) -> Result<Bool, String>
```

Force termination of a supervised process.

**Parameters:**

- `process` — Opaque handle returned by start

**Returns:** Ok(true) when requested or Ok(false) when already exited

**Examples:**

```ntnt
kill(process)  // => Ok(true)  // Force child termination
```

*Since v0.5.3*

---

#### `run`

```ntnt
run(program: String, args: Array<String>, options?: Map) -> Result<Map, String>
```

Run a native program directly and wait for its bounded result.

The operating-system process API receives every argument literally; no shell is invoked. Execution requires NTNT_PROCESS_ENABLE=1 and respects NTNT_PROCESS_ALLOW; both are read from the environment that starts ntnt, before application code runs, and load_env cannot change them. Options: cwd (String), env (Map<String, String | Secret>), clear_env (Bool), stdin/stdout/stderr mode maps, timeout_ms, termination_grace_ms, and max_output_bytes. stdin modes are null, inherit, file, string, and bytes; stdout/stderr modes are capture, inherit, null, and file. File modes require path, output files optionally accept append, and string/bytes input requires data. run() has no default timeout; set timeout_ms whenever execution must be time-bounded.

**Parameters:**

- `program` — Executable path or name resolved through PATH
- `args` — Literal arguments passed directly to the executable
- `options` — Optional cwd, env, stdio, timeout, grace, and output-limit settings

**Returns:** Ok with exit, output, timeout, and duration fields; Err for capability or monitoring failures

**Examples:**

```ntnt
run("/usr/bin/ffmpeg", ["-version"])  // => Ok({...})  // Run without a shell
```

**Errors:**

- **RuntimeError**: process execution is disabled — *Fix: Set NTNT_PROCESS_ENABLE=1 in the environment that starts ntnt for a trusted application*
- **RuntimeError**: Windows batch scripts are not direct executables — *Fix: Invoke an explicitly allowlisted cmd.exe only when shell authority is intentional*

*Since v0.5.3*

---

#### `start`

```ntnt
start(program: String, args: Array<String>, options?: Map) -> Result<Process, String>
```

Start a supervised native process and return an opaque handle. The runtime monitors exit, timeout, and captured-output limits without caller polling. On Unix, the child leads a process group so timeout and shutdown also terminate descendants. start() accepts the same options as run(), but stdout/stderr default to inherit instead of capture.

**Parameters:**

- `program` — Executable path or name resolved through PATH
- `args` — Literal arguments passed directly to the executable
- `options` — Optional cwd, env, stdio, timeout, grace, and output-limit settings

**Returns:** Ok(Process) or an execution/capability error

**Examples:**

```ntnt
start("mlx_audio.server", [])  // => Ok(Process(1))  // Start a supervised service
```

**Gotchas:**

- start defaults stdout and stderr to inherit; select capture only when output is bounded and will be collected
- Completed handles share a 64-entry, 64-MiB terminal-result cache; persist needed results instead of retaining handles indefinitely

**See also:** `run`, `wait`, `try_wait`, `terminate`, `kill`

*Since v0.5.3*

---

#### `terminate`

```ntnt
terminate(process: Process) -> Result<Bool, String>
```

Request graceful termination of a supervised process.

**Parameters:**

- `process` — Opaque handle returned by start

**Returns:** Ok(true) when requested or Ok(false) when already exited

**Examples:**

```ntnt
terminate(process)  // => Ok(true)  // Request graceful termination
```

**Gotchas:**

- Unix sends SIGTERM; Windows uses the supported child termination operation

*Since v0.5.3*

---

#### `try_wait`

```ntnt
try_wait(process: Process) -> Result<Option<Map>, String>
```

Inspect a supervised process without blocking.

**Parameters:**

- `process` — Opaque handle returned by start

**Returns:** Ok(None) while running, Ok(Some(result)) after exit, or Err for an invalid or evicted handle

**Examples:**

```ntnt
try_wait(process)  // => Ok(None)  // Poll without blocking
```

*Since v0.5.3*

---

#### `wait`

```ntnt
wait(process: Process) -> Result<Map, String>
```

Wait for a supervised process and return its cached final result. The runtime retains at most 64 terminal handles and 64 MiB of terminal output; older handles return an invalid-handle error after eviction.

**Parameters:**

- `process` — Opaque handle returned by start

**Returns:** Ok with the final process result or Err for an invalid handle

**Examples:**

```ntnt
wait(process)  // => Ok({success: true, exit_code: Some(0), ...})  // Wait and cache the final result
```

*Since v0.5.3*

---

## std/secrets

Provider-neutral secret lookup with opaque, redacted values

```ntnt
import { get_secret, require_secret } from "std/secrets"
```

### Functions

| Function | Description |
|----------|-------------|
| [`get_secret`](#get_secret) | Looks up a secret by its provider-neutral logical name. |
| [`require_secret`](#require_secret) | Looks up a required secret and fails closed when it is not configured. |

#### `get_secret`

```ntnt
get_secret(name: String) -> Option<Secret>
```

Looks up a secret by its provider-neutral logical name.

`std/secrets` is opt-in and independent of `std/env`: existing `get_env`, `load_env`, and `.env` workflows keep the same behavior in every runtime mode. Secrets-provider configuration is evaluated only when an application calls `get_secret` or `require_secret`.

The environment provider reads the exact environment variable name and is disabled when `NTNT_ENV` is `production` or `prod`. Unix deployments can instead select the generic local secrets-agent provider with `NTNT_SECRETS_PROVIDER=unix-socket`, a comma-separated list of absolute `NTNT_SECRETS_SOCKET_ENDPOINTS`, and the expected non-credential deployment identifier in `NTNT_SECRETS_AUTHORIZATION_SCOPE`. Optional `NTNT_SECRETS_TIMEOUT_MS` is bounded from 10 through 10000 milliseconds. Production socket paths must be beneath `/run/ntnt-secrets`; endpoints are retried twice and failed over only for bounded unavailable results. Plaintext caching remains in the host agent rather than ntnt. Projects with an `ntnt.toml` must declare accessible names under `[secrets.<NAME>]`; undeclared lookups fail before contacting the provider. Declaration metadata may contain `label`, `description`, `required`, and `environments`; secret values are never accepted in the manifest. Secret values remain opaque and redact themselves in output and diagnostics.

**Parameters:**

- `name` — A validated logical secret name

**Returns:** Some(Secret) when configured, otherwise None

**Examples:**

```ntnt
get_secret("STRIPE_SECRET_KEY")  // => Some([REDACTED])  // Optional lookup
```

**Errors:**

- **RuntimeError**: Unsupported secrets provider — *Fix: Select env for development or unix-socket with deployment-scoped socket configuration*

**See also:** `require_secret`

*Since v0.5.1*

---

#### `require_secret`

```ntnt
require_secret(name: String) -> Secret
```

Looks up a required secret and fails closed when it is not configured.

Use this at startup or immediately before an approved secret-consuming sink. In v0.5.1, `std/http.fetch` accepts Secret values as header, cookie, basic-auth, raw body, JSON-leaf, and form values. These requests require HTTPS; APP_ENV=development permits direct HTTP only for localhost and loopback IPs. Templates, public JSON, URL/CSV/string conversion, KV storage, and job payloads reject secrets. There is intentionally no general Secret-to-String reveal function. The error identifies only the logical name and never includes the value.

**Parameters:**

- `name` — A validated logical secret name

**Returns:** The opaque Secret value

**Examples:**

```ntnt
require_secret("STRIPE_SECRET_KEY")  // => [REDACTED]  // Required lookup
```

**Errors:**

- **RuntimeError**: Required secret is not configured — *Fix: Configure the named secret in the selected provider*

**See also:** `get_secret`

*Since v0.5.1*

---

## std/string

String manipulation: splitting, joining, trimming, searching, and transforming text

```ntnt
import { split, join, concat } from "std/string"
```

### Functions

| Function | Description |
|----------|-------------|
| [`capitalize`](#capitalize) | Capitalizes the first character, lowercases the rest. |
| [`capture_all_pattern`](#capture_all_pattern) | Returns all matches with capture groups. |
| [`capture_named_pattern`](#capture_named_pattern) | Returns first match with named capture groups as a map, or None if no match. |
| [`capture_pattern`](#capture_pattern) | Returns first match with capture groups, or None if no match. |
| [`center`](#center) | Centers string with padding on both sides. |
| [`char_at`](#char_at) | Returns character at index. |
| [`chars`](#chars) | Splits string into array of characters. |
| [`concat`](#concat) | Concatenates two strings, or joins an array of strings. |
| [`contains`](#contains) | Checks if string contains substring. |
| [`count`](#count) | Counts occurrences of substring. |
| [`ends_with`](#ends_with) | Checks if string ends with suffix. |
| [`find_all_pattern`](#find_all_pattern) | Returns all regex matches. |
| [`find_pattern`](#find_pattern) | Returns first regex match or None. |
| [`html_escape`](#html_escape) | Escape HTML special characters in a string. |
| [`index_of`](#index_of) | Returns index of first occurrence, or -1 if not found. |
| [`is_alpha`](#is_alpha) | Returns true if string contains only letters. |
| [`is_alphanumeric`](#is_alphanumeric) | Returns true if string contains only letters and digits. |
| [`is_blank`](#is_blank) | Returns true if string is empty or only whitespace. |
| [`is_empty`](#is_empty) | Returns true if string is empty. |
| [`is_lowercase`](#is_lowercase) | Returns true if all letters are lowercase. |
| [`is_numeric`](#is_numeric) | Returns true if string contains only digits. |
| [`is_uppercase`](#is_uppercase) | Returns true if all letters are uppercase. |
| [`is_whitespace`](#is_whitespace) | Returns true if string contains only whitespace. |
| [`join`](#join) | Joins array elements into a string with a delimiter. |
| [`keep_chars`](#keep_chars) | Keeps only characters in the allowed set. |
| [`last_index_of`](#last_index_of) | Returns index of last occurrence, or -1 if not found. |
| [`lines`](#lines) | Splits string by newlines. |
| [`lower`](#lower) | Alias for to_lower. Converts string to lowercase. |
| [`matches`](#matches) | Simple glob matching with * and ? wildcards. |
| [`matches_pattern`](#matches_pattern) | Checks if string matches regex pattern. |
| [`pad_left`](#pad_left) | Pads string on the left to reach target length. |
| [`pad_right`](#pad_right) | Pads string on the right to reach target length. |
| [`remove_chars`](#remove_chars) | Removes all characters in the chars set. |
| [`repeat`](#repeat) | Repeats a string n times. |
| [`replace`](#replace) | Replaces all occurrences of from with to. |
| [`replace_all`](#replace_all) | Alias for replace. Replaces all occurrences of from with to. |
| [`replace_chars`](#replace_chars) | Replaces any character in the chars set with replacement. |
| [`replace_first`](#replace_first) | Replaces first occurrence of from with to. |
| [`replace_pattern`](#replace_pattern) | Replaces all regex matches with replacement. |
| [`reverse`](#reverse) | Reverses a string. |
| [`slugify`](#slugify) | Converts to a URL-friendly slug. |
| [`split`](#split) | Splits a string into an array of substrings. |
| [`split_pattern`](#split_pattern) | Splits string by regex pattern. |
| [`starts_with`](#starts_with) | Checks if string starts with prefix. |
| [`substring`](#substring) | Extracts substring from start to end (exclusive). |
| [`title`](#title) | Capitalizes the first letter of each word. |
| [`to_camel_case`](#to_camel_case) | Converts to camelCase. |
| [`to_kebab_case`](#to_kebab_case) | Converts to kebab-case. |
| [`to_lower`](#to_lower) | Converts string to lowercase. |
| [`to_pascal_case`](#to_pascal_case) | Converts to PascalCase. |
| [`to_snake_case`](#to_snake_case) | Converts to snake_case. |
| [`to_upper`](#to_upper) | Converts string to uppercase. |
| [`trim`](#trim) | Removes leading and trailing whitespace. |
| [`trim_chars`](#trim_chars) | Removes specified characters from both ends. |
| [`trim_end`](#trim_end) | Alias for trim_right. Removes trailing whitespace. |
| [`trim_left`](#trim_left) | Removes leading whitespace. |
| [`trim_right`](#trim_right) | Removes trailing whitespace. |
| [`trim_start`](#trim_start) | Alias for trim_left. Removes leading whitespace. |
| [`truncate`](#truncate) | Truncates string to max length with suffix. |
| [`upper`](#upper) | Alias for to_upper. Converts string to uppercase. |
| [`words`](#words) | Splits string by whitespace. |

#### `capitalize`

```ntnt
capitalize(s: String) -> String
```

Capitalizes the first character, lowercases the rest.

**Parameters:**

- `s` — The string to capitalize

**Examples:**

```ntnt
capitalize("hello")  // => "Hello"  // Capitalize first letter
```

**See also:** `title`, `to_upper`

*Since v0.1.0*

---

#### `capture_all_pattern`

```ntnt
capture_all_pattern(s: String, pattern: String) -> Array<Array<String>>
```

Returns all matches with capture groups.

Each inner array has the full match at index 0 followed by capture groups. Returns an empty array if there are no matches.

**Parameters:**

- `s` — The string to search within
- `pattern` — A regular expression pattern with capture groups

**Returns:** Array of arrays, each containing [full_match, group1, group2, ...]

**Examples:**

```ntnt
capture_all_pattern("2024-01 and 2025-02", r"(\d{4})-(\d{2})")  // => [["2024-01", "2024", "01"], ["2025-02", "2025", "02"]]  // Extract multiple date pairs
capture_all_pattern("no match", r"(\d+)")  // => []  // Returns empty array when no matches
```

**Errors:**

- **RuntimeError**: Invalid regex pattern — *Fix: Check regex syntax*

**See also:** `capture_pattern`, `capture_named_pattern`, `find_all_pattern`

*Since v0.3.10*

---

#### `capture_named_pattern`

```ntnt
capture_named_pattern(s: String, pattern: String) -> Option<Map<String, String>>
```

Returns first match with named capture groups as a map, or None if no match.

Named groups become map keys. Unnamed groups use their numeric index as a string key ("0" for full match, "1", "2", etc.). Unmatched optional groups produce empty string values.

**Parameters:**

- `s` — The string to search within
- `pattern` — A regular expression pattern with named capture groups using (?P<name>...) syntax

**Returns:** Option containing map of group names to matched strings, or None

**Examples:**

```ntnt
capture_named_pattern("2024-01-15", r"(?P<year>\d{4})-(?P<month>\d{2})-(?P<day>\d{2})")  // => Some({"0": "2024-01-15", "year": "2024", "month": "01", "day": "15"})  // Named groups as map keys
capture_named_pattern("no match", r"(?P<num>\d+)")  // => None  // Returns None when no match
```

**Errors:**

- **RuntimeError**: Invalid regex pattern — *Fix: Check regex syntax*

**See also:** `capture_pattern`, `capture_all_pattern`, `find_pattern`

*Since v0.3.10*

---

#### `capture_pattern`

```ntnt
capture_pattern(s: String, pattern: String) -> Option<Array<String>>
```

Returns first match with capture groups, or None if no match.

Returns an array where index 0 is the full match and subsequent indices are the capture groups. Unmatched optional groups produce empty strings.

**Parameters:**

- `s` — The string to search within
- `pattern` — A regular expression pattern with capture groups

**Returns:** Option containing array of [full_match, group1, group2, ...] or None

**Examples:**

```ntnt
capture_pattern("2024-01-15", r"(\d{4})-(\d{2})-(\d{2})")  // => Some(["2024-01-15", "2024", "01", "15"])  // Extract date parts
capture_pattern("no match", r"(\d+)")  // => None  // Returns None when no match
```

**Errors:**

- **RuntimeError**: Invalid regex pattern — *Fix: Check regex syntax*

**See also:** `capture_all_pattern`, `capture_named_pattern`, `find_pattern`

*Since v0.3.10*

---

#### `center`

```ntnt
center(s: String, len: Int, char: String) -> String
```

Centers string with padding on both sides.

**Parameters:**

- `s` — The string to center
- `len` — The desired total length of the result
- `char` — The character to use for padding on both sides

**Examples:**

```ntnt
center("hi", 6, "-")  // => "--hi--"  // Center with dashes
```

**Errors:**

- **RuntimeError**: center() result would be longer than the 100MB limit — *Fix: Check a length that comes from a request before you use it*

**See also:** `pad_left`, `pad_right`

*Since v0.2.0*

---

#### `char_at`

```ntnt
char_at(s: String, index: Int) -> String
```

Returns character at index.

**Parameters:**

- `s` — The string to index into
- `index` — Zero-based position of the character to retrieve

**Examples:**

```ntnt
char_at("hello", 0)  // => "h"  // First character
```

**Errors:**

- **RuntimeError**: Index out of bounds — *Fix: Check string length with len() first*

**See also:** `substring`, `chars`

*Since v0.1.0*

---

#### `chars`

```ntnt
chars(s: String) -> Array<String>
```

Splits string into array of characters.

**Parameters:**

- `s` — The string to split into individual characters

**Examples:**

```ntnt
chars("hi")  // => ["h", "i"]  // Split into characters
```

**See also:** `split`, `char_at`

*Since v0.1.0*

---

#### `concat`

```ntnt
concat(a: String, b: String) -> String
```

Concatenates two strings, or joins an array of strings.

Also accepts an array as the first argument, in which case all elements are concatenated without a delimiter.

**Parameters:**

- `a` — The first string, or an array of strings to concatenate
- `b` — The second string to append

**Examples:**

```ntnt
concat("hello", " world")  // => "hello world"  // Concatenate two strings
```

**See also:** `join`, `split`

*Since v0.1.0*

---

#### `contains`

```ntnt
contains(s: String, substr: String) -> Bool
```

Checks if string contains substring.

**Parameters:**

- `s` — The string to search within
- `substr` — The substring to search for

**Examples:**

```ntnt
contains("hello", "ell")  // => true  // Substring found
```

**See also:** `starts_with`, `ends_with`, `index_of`

*Since v0.1.0*

---

#### `count`

```ntnt
count(s: String, substr: String) -> Int
```

Counts occurrences of substring.

**Parameters:**

- `s` — The string to search within
- `substr` — The substring to count occurrences of

**Examples:**

```ntnt
count("ababa", "a")  // => 3  // Count character occurrences
```

**See also:** `contains`, `index_of`

*Since v0.1.0*

---

#### `ends_with`

```ntnt
ends_with(s: String, suffix: String) -> Bool
```

Checks if string ends with suffix.

**Parameters:**

- `s` — The string to check
- `suffix` — The suffix to look for at the end of the string

**Examples:**

```ntnt
ends_with("hello", "lo")  // => true  // Suffix match
```

**See also:** `starts_with`, `contains`

*Since v0.1.0*

---

#### `find_all_pattern`

```ntnt
find_all_pattern(s: String, pattern: String) -> Array<String>
```

Returns all regex matches.

**Parameters:**

- `s` — The string to search within
- `pattern` — A regular expression pattern to find all occurrences of

**Examples:**

```ntnt
find_all_pattern("a1b2", "\\d")  // => ["1", "2"]  // Find all digits
```

**Errors:**

- **RuntimeError**: Invalid regex pattern — *Fix: Check regex syntax*

**See also:** `find_pattern`, `matches_pattern`, `capture_all_pattern`

*Since v0.2.0*

---

#### `find_pattern`

```ntnt
find_pattern(s: String, pattern: String) -> Option<String>
```

Returns first regex match or None.

**Parameters:**

- `s` — The string to search within
- `pattern` — A regular expression pattern to find

**Examples:**

```ntnt
find_pattern("ab12cd", "\\d+")  // => Some("12")  // Find first digit sequence
```

**Errors:**

- **RuntimeError**: Invalid regex pattern — *Fix: Check regex syntax*

**See also:** `find_all_pattern`, `matches_pattern`, `capture_pattern`

*Since v0.2.0*

---

#### `html_escape`

```ntnt
html_escape(s: String) -> String
```

Escape HTML special characters in a string.

Replaces `&`, `<`, `>`, `"`, and `'` with their HTML entity equivalents. Use this when inserting user-provided content into HTML outside of templates (templates auto-escape by default with `{{var}}`).

**Parameters:**

- `s` — The string to escape.

**Returns:** The escaped string safe for HTML insertion.

**Examples:**

```ntnt
html_escape("<script>alert('xss')</script>")  // => "&lt;script&gt;alert(&#x27;xss&#x27;)&lt;/script&gt;"  // Escape HTML
html_escape("hello & world")  // => "hello &amp; world"  // Escape ampersand
```

**See also:** `contains`, `replace_all`

*Since v0.3.0*

---

#### `index_of`

```ntnt
index_of(s: String, substr: String) -> Int
```

Returns index of first occurrence, or -1 if not found.

**Parameters:**

- `s` — The string to search within
- `substr` — The substring to find the first occurrence of

**Examples:**

```ntnt
index_of("hello", "l")  // => 2  // First occurrence index
```

**See also:** `last_index_of`, `contains`

*Since v0.1.0*

---

#### `is_alpha`

```ntnt
is_alpha(s: String) -> Bool
```

Returns true if string contains only letters.

**Parameters:**

- `s` — The string to check for alphabetic-only content

**Examples:**

```ntnt
is_alpha("abc")  // => true  // All letters
```

**See also:** `is_numeric`, `is_alphanumeric`

*Since v0.2.0*

---

#### `is_alphanumeric`

```ntnt
is_alphanumeric(s: String) -> Bool
```

Returns true if string contains only letters and digits.

**Parameters:**

- `s` — The string to check for alphanumeric-only content

**Examples:**

```ntnt
is_alphanumeric("abc123")  // => true  // Letters and digits
```

**See also:** `is_alpha`, `is_numeric`

*Since v0.2.0*

---

#### `is_blank`

```ntnt
is_blank(s: String) -> Bool
```

Returns true if string is empty or only whitespace.

**Parameters:**

- `s` — The string to check for blankness (empty or whitespace-only)

**Examples:**

```ntnt
is_blank("  ")  // => true  // Whitespace-only is blank
```

**See also:** `is_empty`, `is_whitespace`

*Since v0.2.0*

---

#### `is_empty`

```ntnt
is_empty(s: String) -> Bool
```

Returns true if string is empty.

**Parameters:**

- `s` — The string to check for emptiness

**Examples:**

```ntnt
is_empty("")  // => true  // Empty string
```

**See also:** `is_blank`

*Since v0.1.0*

---

#### `is_lowercase`

```ntnt
is_lowercase(s: String) -> Bool
```

Returns true if all letters are lowercase.

**Parameters:**

- `s` — The string to check for lowercase letters

**Examples:**

```ntnt
is_lowercase("hello")  // => true  // All lowercase
```

**See also:** `is_uppercase`, `to_lower`

*Since v0.2.0*

---

#### `is_numeric`

```ntnt
is_numeric(s: String) -> Bool
```

Returns true if string contains only digits.

**Parameters:**

- `s` — The string to check for numeric-only content

**Examples:**

```ntnt
is_numeric("123")  // => true  // All digits
```

**See also:** `is_alpha`, `is_alphanumeric`

*Since v0.2.0*

---

#### `is_uppercase`

```ntnt
is_uppercase(s: String) -> Bool
```

Returns true if all letters are uppercase.

**Parameters:**

- `s` — The string to check for uppercase letters

**Examples:**

```ntnt
is_uppercase("HELLO")  // => true  // All uppercase
```

**See also:** `is_lowercase`, `to_upper`

*Since v0.2.0*

---

#### `is_whitespace`

```ntnt
is_whitespace(s: String) -> Bool
```

Returns true if string contains only whitespace.

**Parameters:**

- `s` — The string to check for whitespace-only content

**Examples:**

```ntnt
is_whitespace("  \t")  // => true  // Spaces and tabs
```

**See also:** `is_blank`, `is_empty`

*Since v0.2.0*

---

#### `join`

```ntnt
join(arr: Array, delim: String) -> String
```

Joins array elements into a string with a delimiter.

Non-string elements are converted to their string representation.

**Parameters:**

- `arr` — The array of elements to join
- `delim` — The delimiter to insert between elements

**Examples:**

```ntnt
join(["a", "b"], ",")  // => "a,b"  // Join with comma
```

**See also:** `split`, `concat`

*Since v0.1.0*

---

#### `keep_chars`

```ntnt
keep_chars(s: String, allowed: String) -> String
```

Keeps only characters in the allowed set.

**Parameters:**

- `s` — The input string to filter
- `allowed` — The set of characters to keep (all others are removed)

**Examples:**

```ntnt
keep_chars("a1b2", "ab")  // => "ab"  // Keep only letters
```

**See also:** `remove_chars`, `replace_chars`

*Since v0.2.0*

---

#### `last_index_of`

```ntnt
last_index_of(s: String, substr: String) -> Int
```

Returns index of last occurrence, or -1 if not found.

**Parameters:**

- `s` — The string to search within
- `substr` — The substring to find the last occurrence of

**Examples:**

```ntnt
last_index_of("hello", "l")  // => 3  // Last occurrence index
```

**See also:** `index_of`, `contains`

*Since v0.1.0*

---

#### `lines`

```ntnt
lines(s: String) -> Array<String>
```

Splits string by newlines.

**Parameters:**

- `s` — The string to split into newline-delimited lines

**Examples:**

```ntnt
lines("a\nb")  // => ["a", "b"]  // Split by newline
```

**See also:** `split`, `words`

*Since v0.1.0*

---

#### `lower`

```ntnt
lower(s: String) -> String
```

Alias for to_lower. Converts string to lowercase.

**Parameters:**

- `s` — The string to convert to lowercase

**Examples:**

```ntnt
lower("HELLO")  // => "hello"  // Convert to lowercase
```

**See also:** `to_lower`, `upper`

*Since v0.2.0*

---

#### `matches`

```ntnt
matches(s: String, pattern: String) -> Bool
```

Simple glob matching with * and ? wildcards.

Uses glob-style patterns, not regular expressions. Use matches_pattern() for regex matching.

**Parameters:**

- `s` — The string to test against the pattern
- `pattern` — A glob pattern using * (any chars) and ? (single char) wildcards

**Examples:**

```ntnt
matches("hello.txt", "*.txt")  // => true  // Glob wildcard match
```

**See also:** `matches_pattern`, `contains`

*Since v0.2.0*

---

#### `matches_pattern`

```ntnt
matches_pattern(s: String, pattern: String) -> Bool
```

Checks if string matches regex pattern.

**Parameters:**

- `s` — The string to test
- `pattern` — A regular expression pattern to match against

**Examples:**

```ntnt
matches_pattern("test123", "\\d+")  // => true  // Contains digits
```

**Errors:**

- **RuntimeError**: Invalid regex pattern — *Fix: Check regex syntax*

**See also:** `find_pattern`, `replace_pattern`, `matches`

*Since v0.2.0*

---

#### `pad_left`

```ntnt
pad_left(s: String, len: Int, char: String) -> String
```

Pads string on the left to reach target length.

**Parameters:**

- `s` — The string to pad
- `len` — The desired total length of the result
- `char` — The character to use for padding (first char used if multi-char)

**Examples:**

```ntnt
pad_left("5", 3, "0")  // => "005"  // Zero-pad a number
```

**Errors:**

- **RuntimeError**: pad_left() result would be longer than the 100MB limit — *Fix: Check a length that comes from a request before you use it*

**See also:** `pad_right`, `center`

*Since v0.2.0*

---

#### `pad_right`

```ntnt
pad_right(s: String, len: Int, char: String) -> String
```

Pads string on the right to reach target length.

**Parameters:**

- `s` — The string to pad
- `len` — The desired total length of the result
- `char` — The character to use for padding (first char used if multi-char)

**Examples:**

```ntnt
pad_right("5", 3, "0")  // => "500"  // Pad right with zeros
```

**Errors:**

- **RuntimeError**: pad_right() result would be longer than the 100MB limit — *Fix: Check a length that comes from a request before you use it*

**See also:** `pad_left`, `center`

*Since v0.2.0*

---

#### `remove_chars`

```ntnt
remove_chars(s: String, chars: String) -> String
```

Removes all characters in the chars set.

**Parameters:**

- `s` — The input string to remove characters from
- `chars` — The set of characters to remove (each character is matched individually)

**Examples:**

```ntnt
remove_chars("a!b?", "!?")  // => "ab"  // Remove punctuation
```

**See also:** `replace_chars`, `keep_chars`

*Since v0.2.0*

---

#### `repeat`

```ntnt
repeat(s: String, n: Int) -> String
```

Repeats a string n times.

**Parameters:**

- `s` — The string to repeat
- `n` — The number of times to repeat the string

**Examples:**

```ntnt
repeat("ab", 3)  // => "ababab"  // Repeat string three times
```

**Errors:**

- **RuntimeError**: repeat count must be non-negative — *Fix: Ensure n >= 0*
- **RuntimeError**: repeat() result would be longer than the 100MB limit — *Fix: Check a length that comes from a request before you use it*

**See also:** `pad_left`, `pad_right`

*Since v0.1.0*

---

#### `replace`

```ntnt
replace(s: String, from: String, to: String) -> String
```

Replaces all occurrences of from with to.

**Parameters:**

- `s` — The input string to perform replacements on
- `from` — The substring to search for
- `to` — The replacement string for each occurrence

**Examples:**

```ntnt
replace("hello", "l", "L")  // => "heLLo"  // Replace all occurrences
```

**See also:** `replace_first`, `replace_chars`, `replace_pattern`, `replace_all`

*Since v0.1.0*

---

#### `replace_all`

```ntnt
replace_all(s: String, from: String, to: String) -> String
```

Alias for replace. Replaces all occurrences of from with to.

**Parameters:**

- `s` — The input string to perform replacements on
- `from` — The substring to search for
- `to` — The replacement string for each occurrence

**Examples:**

```ntnt
replace_all("hello", "l", "L")  // => "heLLo"  // Replace all occurrences
```

**See also:** `replace`

*Since v0.2.0*

---

#### `replace_chars`

```ntnt
replace_chars(s: String, chars: String, repl: String) -> String
```

Replaces any character in the chars set with replacement.

**Parameters:**

- `s` — The input string to perform replacements on
- `chars` — The set of characters to replace (each character is matched individually)
- `repl` — The replacement string for each matched character

**Examples:**

```ntnt
replace_chars("a.b_c", "._", "-")  // => "a-b-c"  // Replace characters from set
```

**See also:** `remove_chars`, `keep_chars`, `replace`

*Since v0.2.0*

---

#### `replace_first`

```ntnt
replace_first(s: String, from: String, to: String) -> String
```

Replaces first occurrence of from with to.

**Parameters:**

- `s` — The input string to perform the replacement on
- `from` — The substring to search for
- `to` — The replacement string for the first match

**Examples:**

```ntnt
replace_first("abab", "a", "X")  // => "Xbab"  // Replace first only
```

**See also:** `replace`, `replace_pattern`

*Since v0.1.0*

---

#### `replace_pattern`

```ntnt
replace_pattern(s: String, pattern: String, repl: String) -> String
```

Replaces all regex matches with replacement.

**Parameters:**

- `s` — The input string to search within
- `pattern` — A regular expression pattern to match against
- `repl` — The replacement string for each match

**Examples:**

```ntnt
replace_pattern("a1b2", "\\d", "X")  // => "aXbX"  // Replace digits with X
```

**Errors:**

- **RuntimeError**: Invalid regex pattern — *Fix: Check regex syntax*

**See also:** `matches_pattern`, `find_pattern`, `split_pattern`, `capture_pattern`, `replace`

*Since v0.2.0*

---

#### `reverse`

```ntnt
reverse(s: String) -> String
```

Reverses a string.

**Parameters:**

- `s` — The string to reverse

**Examples:**

```ntnt
reverse("abc")  // => "cba"  // Reverse characters
```

*Since v0.1.0*

---

#### `slugify`

```ntnt
slugify(s: String) -> String
```

Converts to a URL-friendly slug.

Lowercases, replaces spaces and underscores with hyphens, removes non-alphanumeric characters, and collapses consecutive hyphens.

**Parameters:**

- `s` — The string to convert into a URL-friendly slug

**Examples:**

```ntnt
slugify("Hello World!")  // => "hello-world"  // URL-friendly slug
```

**See also:** `to_kebab_case`, `to_snake_case`

*Since v0.2.0*

---

#### `split`

```ntnt
split(s: String, delim: String) -> Array<String>
```

Splits a string into an array of substrings.

When the delimiter is not found, returns a single-element array containing the original string. An empty delimiter splits into individual characters.

**Parameters:**

- `s` — The string to split
- `delim` — The delimiter to split on

**Examples:**

```ntnt
split("a,b,c", ",")  // => ["a", "b", "c"]  // Basic comma-separated split
split("no-match", ",")  // => ["no-match"]  // No delimiter found returns original in array
```

**See also:** `join`, `chars`, `split_pattern`

*Since v0.1.0*

---

#### `split_pattern`

```ntnt
split_pattern(s: String, pattern: String) -> Array<String>
```

Splits string by regex pattern.

**Parameters:**

- `s` — The string to split
- `pattern` — A regular expression pattern to split on

**Examples:**

```ntnt
split_pattern("a1b2c", "\\d")  // => ["a", "b", "c"]  // Split on digits
```

**Errors:**

- **RuntimeError**: Invalid regex pattern — *Fix: Check regex syntax*

**See also:** `split`, `find_all_pattern`

*Since v0.2.0*

---

#### `starts_with`

```ntnt
starts_with(s: String, prefix: String) -> Bool
```

Checks if string starts with prefix.

**Parameters:**

- `s` — The string to check
- `prefix` — The prefix to test for

**Examples:**

```ntnt
starts_with("hello", "he")  // => true  // Prefix match
```

**See also:** `ends_with`, `contains`

*Since v0.1.0*

---

#### `substring`

```ntnt
substring(s: String, start: Int, end: Int) -> String
```

Extracts substring from start to end (exclusive).

**Parameters:**

- `s` — The source string to extract from
- `start` — The zero-based starting index (inclusive)
- `end` — The zero-based ending index (exclusive)

**Examples:**

```ntnt
substring("hello", 1, 4)  // => "ell"  // Extract middle portion
```

**Errors:**

- **RuntimeError**: Invalid substring range — *Fix: Ensure 0 <= start <= end <= len(s)*

**See also:** `char_at`, `chars`

*Since v0.1.0*

---

#### `title`

```ntnt
title(s: String) -> String
```

Capitalizes the first letter of each word.

**Parameters:**

- `s` — The string to convert to title case

**Examples:**

```ntnt
title("hello world")  // => "Hello World"  // Title case each word
```

**See also:** `capitalize`, `to_upper`

*Since v0.1.0*

---

#### `to_camel_case`

```ntnt
to_camel_case(s: String) -> String
```

Converts to camelCase.

**Parameters:**

- `s` — The string to convert to camelCase

**Examples:**

```ntnt
to_camel_case("hello_world")  // => "helloWorld"  // snake_case to camelCase
```

**See also:** `to_snake_case`, `to_pascal_case`, `to_kebab_case`

*Since v0.1.0*

---

#### `to_kebab_case`

```ntnt
to_kebab_case(s: String) -> String
```

Converts to kebab-case.

**Parameters:**

- `s` — The string to convert to kebab-case

**Examples:**

```ntnt
to_kebab_case("helloWorld")  // => "hello-world"  // camelCase to kebab-case
```

**See also:** `to_snake_case`, `to_camel_case`, `slugify`

*Since v0.1.0*

---

#### `to_lower`

```ntnt
to_lower(s: String) -> String
```

Converts string to lowercase.

**Parameters:**

- `s` — The string to convert to lowercase

**Examples:**

```ntnt
to_lower("HELLO")  // => "hello"  // Convert to lowercase
```

**See also:** `to_upper`, `capitalize`, `lower`

*Since v0.1.0*

---

#### `to_pascal_case`

```ntnt
to_pascal_case(s: String) -> String
```

Converts to PascalCase.

**Parameters:**

- `s` — The string to convert to PascalCase

**Examples:**

```ntnt
to_pascal_case("hello_world")  // => "HelloWorld"  // snake_case to PascalCase
```

**See also:** `to_snake_case`, `to_camel_case`, `to_kebab_case`

*Since v0.1.0*

---

#### `to_snake_case`

```ntnt
to_snake_case(s: String) -> String
```

Converts to snake_case.

**Parameters:**

- `s` — The string to convert to snake_case

**Examples:**

```ntnt
to_snake_case("helloWorld")  // => "hello_world"  // camelCase to snake_case
```

**See also:** `to_camel_case`, `to_pascal_case`, `to_kebab_case`

*Since v0.1.0*

---

#### `to_upper`

```ntnt
to_upper(s: String) -> String
```

Converts string to uppercase.

**Parameters:**

- `s` — The string to convert to uppercase

**Examples:**

```ntnt
to_upper("hello")  // => "HELLO"  // Convert to uppercase
```

**See also:** `to_lower`, `capitalize`, `upper`

*Since v0.1.0*

---

#### `trim`

```ntnt
trim(s: String) -> String
```

Removes leading and trailing whitespace.

**Parameters:**

- `s` — The string to trim

**Examples:**

```ntnt
trim("  hello  ")  // => "hello"  // Trim both ends
```

**See also:** `trim_left`, `trim_right`, `trim_chars`

*Since v0.1.0*

---

#### `trim_chars`

```ntnt
trim_chars(s: String, chars: String) -> String
```

Removes specified characters from both ends.

**Parameters:**

- `s` — The string to trim
- `chars` — The set of characters to remove from both ends

**Examples:**

```ntnt
trim_chars("-hello-", "-")  // => "hello"  // Trim specific character
```

**See also:** `trim`, `remove_chars`

*Since v0.1.0*

---

#### `trim_end`

```ntnt
trim_end(s: String) -> String
```

Alias for trim_right. Removes trailing whitespace.

**Parameters:**

- `s` — The string to trim from the right

**Examples:**

```ntnt
trim_end("hello  ")  // => "hello"  // Remove trailing spaces
```

**See also:** `trim_right`, `trim_start`

*Since v0.3.0*

---

#### `trim_left`

```ntnt
trim_left(s: String) -> String
```

Removes leading whitespace.

**Parameters:**

- `s` — The string to trim from the left

**Examples:**

```ntnt
trim_left("  hello")  // => "hello"  // Remove leading spaces
```

**See also:** `trim`, `trim_right`, `trim_start`

*Since v0.1.0*

---

#### `trim_right`

```ntnt
trim_right(s: String) -> String
```

Removes trailing whitespace.

**Parameters:**

- `s` — The string to trim from the right

**Examples:**

```ntnt
trim_right("hello  ")  // => "hello"  // Remove trailing spaces
```

**See also:** `trim`, `trim_left`, `trim_end`

*Since v0.1.0*

---

#### `trim_start`

```ntnt
trim_start(s: String) -> String
```

Alias for trim_left. Removes leading whitespace.

**Parameters:**

- `s` — The string to trim from the left

**Examples:**

```ntnt
trim_start("  hello")  // => "hello"  // Remove leading spaces
```

**See also:** `trim_left`, `trim_end`

*Since v0.3.0*

---

#### `truncate`

```ntnt
truncate(s: String, max_len: Int, suffix: String) -> String
```

Truncates string to max length with suffix.

If the string is shorter than max_len, it is returned unchanged.

**Parameters:**

- `s` — The string to truncate
- `max_len` — The maximum length of the resulting string (including suffix)
- `suffix` — The string to append when truncation occurs (e.g. "...")

**Examples:**

```ntnt
truncate("hello world", 8, "...")  // => "hello..."  // Truncate with ellipsis
```

**See also:** `substring`

*Since v0.2.0*

---

#### `upper`

```ntnt
upper(s: String) -> String
```

Alias for to_upper. Converts string to uppercase.

**Parameters:**

- `s` — The string to convert to uppercase

**Examples:**

```ntnt
upper("hello")  // => "HELLO"  // Convert to uppercase
```

**See also:** `to_upper`, `lower`

*Since v0.2.0*

---

#### `words`

```ntnt
words(s: String) -> Array<String>
```

Splits string by whitespace.

**Parameters:**

- `s` — The string to split into whitespace-delimited words

**Examples:**

```ntnt
words("hello world")  // => ["hello", "world"]  // Split by whitespace
```

**See also:** `split`, `lines`

*Since v0.1.0*

---

## std/time

Date, time, and duration operations

```ntnt
import { monotonic_now, monotonic_elapsed, monotonic_deadline } from "std/time"
```

### Functions

| Function | Description |
|----------|-------------|
| [`add_days`](#add_days) | Adds days to a Unix timestamp. |
| [`add_hours`](#add_hours) | Adds hours to a Unix timestamp. |
| [`add_minutes`](#add_minutes) | Adds minutes to a Unix timestamp. |
| [`add_months`](#add_months) | Adds months to a Unix timestamp with calendar-aware logic. |
| [`add_seconds`](#add_seconds) | Adds seconds to a Unix timestamp. |
| [`add_weeks`](#add_weeks) | Adds weeks to a Unix timestamp. |
| [`add_years`](#add_years) | Adds years to a Unix timestamp with calendar-aware logic. |
| [`after`](#after) | Checks whether the first timestamp is after the second. |
| [`before`](#before) | Checks whether the first timestamp is before the second. |
| [`day`](#day) | Extracts the day of the month from a Unix timestamp (UTC). |
| [`day_of_year`](#day_of_year) | Extracts the ordinal day of the year from a timestamp (UTC). |
| [`diff`](#diff) | Computes the difference between two timestamps. |
| [`duration_millis`](#duration_millis) | Creates a duration map from milliseconds (legacy utility). |
| [`duration_secs`](#duration_secs) | Creates a duration map from seconds (legacy utility). |
| [`elapsed`](#elapsed) | Returns the number of milliseconds elapsed since the given start time. |
| [`equal`](#equal) | Checks whether two timestamps are equal. |
| [`format`](#format) | Formats a Unix timestamp as a string using a strftime format pattern (UTC). |
| [`format_in`](#format_in) | Formats a Unix timestamp as a string in the specified timezone. |
| [`format_timestamp`](#format_timestamp) | Formats a Unix timestamp as a string (legacy alias for format()). |
| [`from_now`](#from_now) | Human-friendly relative time: "3 hours ago", "in 2 days", "just now". |
| [`hour`](#hour) | Extracts the hour from a Unix timestamp (UTC). |
| [`is_leap_year`](#is_leap_year) | Checks whether the year of the given timestamp is a leap year. |
| [`list_timezones`](#list_timezones) | Returns a list of commonly used IANA timezone identifiers. |
| [`make_date`](#make_date) | Creates a Unix timestamp for midnight UTC from date components. |
| [`make_time`](#make_time) | Creates a Unix timestamp from individual date and time components (UTC). |
| [`minute`](#minute) | Extracts the minute from a Unix timestamp (UTC). |
| [`monotonic_deadline`](#monotonic_deadline) | Checked process-local deadline. Zero is immediate; negative or overflowing timeouts return Err. |
| [`monotonic_elapsed`](#monotonic_elapsed) | Elapsed monotonic milliseconds. Negative or future starts return Err. |
| [`monotonic_now`](#monotonic_now) | Nondecreasing process-local milliseconds from one Instant origin; not Unix time or cross-process persistent. |
| [`monotonic_remaining`](#monotonic_remaining) | Remaining monotonic milliseconds, saturating at zero. Negative deadlines return Err. |
| [`month`](#month) | Extracts the month from a Unix timestamp (UTC). |
| [`month_name`](#month_name) | Returns the full English name of the month for a timestamp (UTC). |
| [`now`](#now) | Returns the current Unix timestamp in seconds (UTC). |
| [`now_millis`](#now_millis) | Returns the current Unix timestamp in milliseconds. |
| [`now_nanos`](#now_nanos) | Returns the current Unix timestamp in nanoseconds. |
| [`parse_datetime`](#parse_datetime) | Parses a date/time string into a Unix timestamp using the given format. |
| [`parse_iso`](#parse_iso) | Parses an ISO 8601 (RFC 3339) string into a Unix timestamp. |
| [`second`](#second) | Extracts the second from a Unix timestamp (UTC). |
| [`sleep`](#sleep) | Pauses execution for the specified number of milliseconds. |
| [`time_ago`](#time_ago) | Alias of from_now(): "3 hours ago", "in 2 days", "just now". |
| [`to_iso`](#to_iso) | Formats a Unix timestamp as an ISO 8601 (RFC 3339) string. |
| [`to_timezone`](#to_timezone) | Converts a Unix timestamp to a datetime map in the specified timezone. |
| [`to_utc`](#to_utc) | Converts a Unix timestamp to a UTC datetime map. |
| [`weekday`](#weekday) | Extracts the day of the week from a Unix timestamp (UTC). |
| [`weekday_name`](#weekday_name) | Returns the full English name of the weekday for a timestamp (UTC). |
| [`year`](#year) | Extracts the year from a Unix timestamp (UTC). |

#### `add_days`

```ntnt
add_days(timestamp: Int, days: Int) -> Int
```

Adds days to a Unix timestamp.

Multiplies days by 86400 and adds to the timestamp. Use negative values to subtract. Not calendar-aware (always 86400 seconds per day). For DST-sensitive calculations, use to_timezone() with manual adjustment.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `days` — Number of days to add (negative to subtract)

**Returns:** New Unix timestamp with days added

**Examples:**

```ntnt
add_days(0, 1)  // => 86400  // Add 1 day to epoch
```

**Errors:**

- **TypeError**: add_days() requires (timestamp: Int, days: Int) — *Fix: Pass two Int arguments*

**See also:** `add_seconds`, `add_hours`, `add_weeks`, `add_months`, `diff`

*Since v0.1.0*

---

#### `add_hours`

```ntnt
add_hours(timestamp: Int, hours: Int) -> Int
```

Adds hours to a Unix timestamp.

Multiplies hours by 3600 and adds to the timestamp. Use negative values to subtract.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `hours` — Number of hours to add (negative to subtract)

**Returns:** New Unix timestamp with hours added

**Examples:**

```ntnt
add_hours(0, 2)  // => 7200  // Add 2 hours to epoch
```

**Errors:**

- **TypeError**: add_hours() requires (timestamp: Int, hours: Int) — *Fix: Pass two Int arguments*

**See also:** `add_seconds`, `add_minutes`, `add_days`, `add_weeks`, `diff`

*Since v0.1.0*

---

#### `add_minutes`

```ntnt
add_minutes(timestamp: Int, minutes: Int) -> Int
```

Adds minutes to a Unix timestamp.

Multiplies minutes by 60 and adds to the timestamp. Use negative values to subtract.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `minutes` — Number of minutes to add (negative to subtract)

**Returns:** New Unix timestamp with minutes added

**Examples:**

```ntnt
add_minutes(0, 5)  // => 300  // Add 5 minutes to epoch
```

**Errors:**

- **TypeError**: add_minutes() requires (timestamp: Int, minutes: Int) — *Fix: Pass two Int arguments*

**See also:** `add_seconds`, `add_hours`, `add_days`, `add_weeks`, `diff`

*Since v0.1.0*

---

#### `add_months`

```ntnt
add_months(timestamp: Int, months: Int) -> Int
```

Adds months to a Unix timestamp with calendar-aware logic.

Properly handles month boundaries and varying month lengths. For example, Jan 31 + 1 month = Feb 28 (or 29 in a leap year). Preserves the time-of-day component.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `months` — Number of months to add (negative to subtract)

**Returns:** New Unix timestamp with months added

**Examples:**

```ntnt
add_months(0, 1)  // => 2678400  // Add 1 month to epoch (Jan->Feb)
```

**Errors:**

- **TypeError**: add_months() requires (timestamp: Int, months: Int) — *Fix: Pass two Int arguments*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*
- **RuntimeError**: Invalid date after month addition — *Fix: The resulting date is out of representable range*

**See also:** `add_years`, `add_days`, `add_weeks`, `diff`

*Since v0.1.0*

---

#### `add_seconds`

```ntnt
add_seconds(timestamp: Int, seconds: Int) -> Int
```

Adds seconds to a Unix timestamp.

Simple arithmetic addition. Use negative values to subtract.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `seconds` — Number of seconds to add (negative to subtract)

**Returns:** New Unix timestamp with seconds added

**Examples:**

```ntnt
add_seconds(0, 60)  // => 60  // Add 60 seconds to epoch
```

**Errors:**

- **TypeError**: add_seconds() requires (timestamp: Int, seconds: Int) — *Fix: Pass two Int arguments*

**See also:** `add_minutes`, `add_hours`, `add_days`, `add_weeks`, `diff`

*Since v0.1.0*

---

#### `add_weeks`

```ntnt
add_weeks(timestamp: Int, weeks: Int) -> Int
```

Adds weeks to a Unix timestamp.

Multiplies weeks by 604800 (7 * 86400) and adds to the timestamp. Use negative values to subtract.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `weeks` — Number of weeks to add (negative to subtract)

**Returns:** New Unix timestamp with weeks added

**Examples:**

```ntnt
add_weeks(0, 1)  // => 604800  // Add 1 week to epoch
```

**Errors:**

- **TypeError**: add_weeks() requires (timestamp: Int, weeks: Int) — *Fix: Pass two Int arguments*

**See also:** `add_days`, `add_months`, `add_years`, `diff`

*Since v0.1.0*

---

#### `add_years`

```ntnt
add_years(timestamp: Int, years: Int) -> Int
```

Adds years to a Unix timestamp with calendar-aware logic.

Properly handles leap year boundaries. For example, Feb 29 of a leap year + 1 year = Feb 28 (non-leap year). Preserves the time-of-day component.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `years` — Number of years to add (negative to subtract)

**Returns:** New Unix timestamp with years added

**Examples:**

```ntnt
add_years(0, 1)  // => 31536000  // Add 1 year to epoch
```

**Errors:**

- **TypeError**: add_years() requires (timestamp: Int, years: Int) — *Fix: Pass two Int arguments*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*
- **RuntimeError**: Invalid date after year addition — *Fix: The resulting date is out of representable range*

**See also:** `add_months`, `add_days`, `is_leap_year`, `diff`

*Since v0.1.0*

---

#### `after`

```ntnt
after(timestamp1: Int, timestamp2: Int) -> Bool
```

Checks whether the first timestamp is after the second.

Returns true if timestamp1 > timestamp2.

**Parameters:**

- `timestamp1` — First Unix timestamp in seconds
- `timestamp2` — Second Unix timestamp in seconds

**Returns:** true if timestamp1 is later than timestamp2

**Examples:**

```ntnt
after(86400, 0)  // => true  // Day 1 is after epoch
after(0, 86400)  // => false  // Epoch is not after day 1
```

**Errors:**

- **TypeError**: after() requires two timestamps — *Fix: Pass two Int arguments*

**See also:** `before`, `equal`, `diff`

*Since v0.1.0*

---

#### `before`

```ntnt
before(timestamp1: Int, timestamp2: Int) -> Bool
```

Checks whether the first timestamp is before the second.

Returns true if timestamp1 < timestamp2.

**Parameters:**

- `timestamp1` — First Unix timestamp in seconds
- `timestamp2` — Second Unix timestamp in seconds

**Returns:** true if timestamp1 is earlier than timestamp2

**Examples:**

```ntnt
before(0, 86400)  // => true  // Epoch is before day 1
before(86400, 0)  // => false  // Day 1 is not before epoch
```

**Errors:**

- **TypeError**: before() requires two timestamps — *Fix: Pass two Int arguments*

**See also:** `after`, `equal`, `diff`

*Since v0.1.0*

---

#### `day`

```ntnt
day(timestamp: Int) -> Int
```

Extracts the day of the month from a Unix timestamp (UTC).

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** The day as an integer (1-31)

**Examples:**

```ntnt
day(0)  // => 1  // Epoch is the 1st
```

**Errors:**

- **TypeError**: day() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `year`, `month`, `day_of_year`, `weekday`, `to_utc`

*Since v0.1.0*

---

#### `day_of_year`

```ntnt
day_of_year(timestamp: Int) -> Int
```

Extracts the ordinal day of the year from a timestamp (UTC).

Returns the day number within the year (1-366).

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** The ordinal day of the year (1-366)

**Examples:**

```ntnt
day_of_year(0)  // => 1  // Epoch is day 1 of the year
```

**Errors:**

- **TypeError**: day_of_year() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `day`, `weekday`, `is_leap_year`

*Since v0.1.0*

---

#### `diff`

```ntnt
diff(timestamp1: Int, timestamp2: Int) -> Map
```

Computes the difference between two timestamps.

Returns a map with the difference expressed in multiple units: { seconds, minutes, hours, days }. The result is timestamp1 - timestamp2, so it is positive when timestamp1 is later.

**Parameters:**

- `timestamp1` — First Unix timestamp in seconds
- `timestamp2` — Second Unix timestamp in seconds

**Returns:** Map with keys: seconds, minutes, hours, days (all Int)

**Examples:**

```ntnt
diff(86400, 0).days  // => 1  // One day difference
diff(3600, 0).hours  // => 1  // One hour difference
```

**Errors:**

- **TypeError**: diff() requires two timestamps — *Fix: Pass two Int arguments*

**See also:** `before`, `after`, `equal`

*Since v0.1.0*

---

#### `duration_millis`

```ntnt
duration_millis(milliseconds: Int) -> Map
```

Creates a duration map from milliseconds (legacy utility).

Converts a duration in milliseconds to a map with keys: secs, millis, nanos. Retained for backward compatibility. Prefer using the SECOND/MINUTE/HOUR constants with arithmetic in new code.

**Parameters:**

- `milliseconds` — Duration in milliseconds

**Returns:** Map with keys: secs (Int), millis (Int), nanos (Int)

**Examples:**

```ntnt
duration_millis(1000).secs  // => 1  // 1000 milliseconds = 1 second
duration_millis(500).nanos  // => 500000000  // 500ms in nanoseconds
```

**Errors:**

- **TypeError**: duration_millis() requires an integer — *Fix: Pass an Int value*

**See also:** `duration_secs`, `SECOND`, `MINUTE`, `HOUR`

*Since v0.1.0*

---

#### `duration_secs`

```ntnt
duration_secs(seconds: Int) -> Map
```

Creates a duration map from seconds (legacy utility).

Converts a duration in seconds to a map with keys: secs, millis, nanos. Retained for backward compatibility. Prefer using the SECOND/MINUTE/HOUR constants with arithmetic in new code.

**Parameters:**

- `seconds` — Duration in seconds

**Returns:** Map with keys: secs (Int), millis (Int), nanos (Int)

**Examples:**

```ntnt
duration_secs(1).millis  // => 1000  // 1 second = 1000 milliseconds
duration_secs(1).nanos  // => 1000000000  // 1 second = 1 billion nanoseconds
```

**Errors:**

- **TypeError**: duration_secs() requires an integer — *Fix: Pass an Int value*

**See also:** `duration_millis`, `SECOND`, `MINUTE`, `HOUR`

*Since v0.1.0*

---

#### `elapsed`

```ntnt
elapsed(start_millis: Int) -> Int
```

Returns the number of milliseconds elapsed since the given start time.

Computes (now_millis() - start_millis). Useful for measuring execution time of code blocks.

**Parameters:**

- `start_millis` — A starting timestamp in milliseconds (from now_millis())

**Returns:** Milliseconds elapsed since start_millis

**Examples:**

```ntnt
elapsed(now_millis())  // => 0  // Elapsed time is near 0 when called immediately
```

**Errors:**

- **TypeError**: elapsed() requires a start timestamp — *Fix: Pass an Int value from now_millis()*

**See also:** `now_millis`, `now`, `sleep`

*Since v0.1.0*

---

#### `equal`

```ntnt
equal(timestamp1: Int, timestamp2: Int) -> Bool
```

Checks whether two timestamps are equal.

Returns true if both timestamps represent the same instant.

**Parameters:**

- `timestamp1` — First Unix timestamp in seconds
- `timestamp2` — Second Unix timestamp in seconds

**Returns:** true if both timestamps are the same value

**Examples:**

```ntnt
equal(0, 0)  // => true  // Same timestamps are equal
equal(0, 1)  // => false  // Different timestamps are not equal
```

**Errors:**

- **TypeError**: equal() requires two timestamps — *Fix: Pass two Int arguments*

**See also:** `before`, `after`, `diff`

*Since v0.1.0*

---

#### `format`

```ntnt
format(timestamp: Int, format_str: String) -> String
```

Formats a Unix timestamp as a string using a strftime format pattern (UTC).

Supports standard strftime directives: %Y %m %d %H %M %S %f %Z %z %a %A %b %B %j %U %W %w. To format in a specific timezone, use format_in() instead.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `format_str` — strftime-compatible format string

**Returns:** Formatted date/time string

**Examples:**

```ntnt
format(0, "%Y-%m-%d")  // => "1970-01-01"  // Epoch date formatted
```

**Errors:**

- **TypeError**: format() requires (timestamp: Int, format: String) — *Fix: Pass an Int timestamp and a String format*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*
- **RuntimeError**: Invalid date format: %Q — *Fix: Use the strftime directives, and write a literal % as %%*

**See also:** `format_in`, `to_iso`, `format_timestamp`

*Since v0.1.0*

---

#### `format_in`

```ntnt
format_in(timestamp: Int, timezone: String, format_str: String) -> String
```

Formats a Unix timestamp as a string in the specified timezone.

Combines timezone conversion and formatting in a single call. Uses strftime directives: %Y %m %d %H %M %S %f %Z %z %a %A %b %B %j %U %W %w.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `timezone` — IANA timezone string (e.g., "America/New_York")
- `format_str` — strftime-compatible format string

**Returns:** Formatted date/time string in the given timezone

**Examples:**

```ntnt
format_in(0, "UTC", "%Y-%m-%d %H:%M:%S")  // => "1970-01-01 00:00:00"  // Epoch in UTC
```

**Errors:**

- **TypeError**: format_in() requires (timestamp: Int, timezone: String, format: String) — *Fix: Pass Int, String, String arguments*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*
- **RuntimeError**: Invalid timezone — *Fix: Use IANA format like 'America/New_York'*
- **RuntimeError**: Invalid date format: %Q — *Fix: Use the strftime directives, and write a literal % as %%*

**See also:** `format`, `to_timezone`, `to_iso`, `list_timezones`

*Since v0.1.0*

---

#### `format_timestamp`

```ntnt
format_timestamp(timestamp: Int, format_str: String) -> String
```

Formats a Unix timestamp as a string (legacy alias for format()).

Deprecated alias for format(). Retained for backward compatibility. Prefer using format() in new code.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `format_str` — strftime-compatible format string

**Returns:** Formatted date/time string

**Examples:**

```ntnt
format_timestamp(0, "%Y-%m-%d")  // => "1970-01-01"  // Epoch date formatted
```

**Errors:**

- **TypeError**: format_timestamp() requires int and format string — *Fix: Pass an Int timestamp and a String format*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*
- **RuntimeError**: Invalid date format: %Q — *Fix: Use the strftime directives, and write a literal % as %%*

**See also:** `format`, `format_in`, `to_iso`

*Since v0.1.0*

---

#### `from_now`

```ntnt
from_now(timestamp: Int) -> String
```

Human-friendly relative time: "3 hours ago", "in 2 days", "just now".

Takes a Unix timestamp in seconds (as returned by now()) and renders its distance from the current time. Past timestamps read "N units ago", future ones "in N units"; anything within 60 seconds is "just now". Units step through minutes, hours, days, months (30-day) and years (365-day).

**Parameters:**

- `timestamp` — Unix timestamp in seconds.

**Returns:** The relative description.

**Examples:**

```ntnt
from_now(now() - 7200)  // => "2 hours ago"  // Past timestamp
from_now(now() + 172800)  // => "in 2 days"  // Future timestamp
from_now(now())  // => "just now"  // Current moment
```

**See also:** `time_ago`, `now`, `diff`, `format`

*Since v0.4.12*

---

#### `hour`

```ntnt
hour(timestamp: Int) -> Int
```

Extracts the hour from a Unix timestamp (UTC).

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** The hour as an integer (0-23)

**Examples:**

```ntnt
hour(0)  // => 0  // Epoch is midnight
```

**Errors:**

- **TypeError**: hour() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `minute`, `second`, `year`, `month`, `day`, `to_utc`

*Since v0.1.0*

---

#### `is_leap_year`

```ntnt
is_leap_year(timestamp: Int) -> Bool
```

Checks whether the year of the given timestamp is a leap year.

Uses the standard Gregorian leap year rules: divisible by 4, except centuries unless also divisible by 400.

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** true if the timestamp falls in a leap year

**Examples:**

```ntnt
is_leap_year(0)  // => false  // 1970 is not a leap year
```

**Errors:**

- **TypeError**: is_leap_year() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `year`, `day_of_year`, `add_years`

*Since v0.1.0*

---

#### `list_timezones`

```ntnt
list_timezones() -> Array<String>
```

Returns a list of commonly used IANA timezone identifiers.

Provides a curated set of ~25 widely-used timezone strings that can be passed to to_timezone() and format_in(). Includes major cities across all continents.

**Returns:** Array of IANA timezone identifier strings

**Examples:**

```ntnt
list_timezones()[0]  // => "UTC"  // First timezone is UTC
```

**See also:** `to_timezone`, `format_in`

*Since v0.1.0*

---

#### `make_date`

```ntnt
make_date(year: Int, month: Int, day: Int) -> Result<Int, String>
```

Creates a Unix timestamp for midnight UTC from date components.

Shorthand for make_time(year, month, day, 0, 0, 0). Returns a Result so invalid dates are handled gracefully.

**Parameters:**

- `year` — The year (e.g., 2024)
- `month` — The month (1-12)
- `day` — The day (1-31)

**Returns:** Result containing the Unix timestamp at midnight UTC, or an error message on failure

**Examples:**

```ntnt
make_date(1970, 1, 1)  // => Result::Ok(0)  // Epoch date
```

**Errors:**

- **TypeError**: make_date() requires 3 integers: (year, month, day) — *Fix: Pass three Int arguments*

**See also:** `make_time`, `parse_datetime`, `year`, `month`, `day`

*Since v0.1.0*

---

#### `make_time`

```ntnt
make_time(year: Int, month: Int, day: Int, hour: Int, minute: Int, second: Int) -> Result<Int, String>
```

Creates a Unix timestamp from individual date and time components (UTC).

Validates the components and returns a Result. Invalid combinations (e.g., month 13 or day 32) produce an Err variant.

**Parameters:**

- `year` — The year (e.g., 2024)
- `month` — The month (1-12)
- `day` — The day (1-31)
- `hour` — The hour (0-23)
- `minute` — The minute (0-59)
- `second` — The second (0-59)

**Returns:** Result containing the Unix timestamp on success, or an error message on failure

**Examples:**

```ntnt
make_time(1970, 1, 1, 0, 0, 0)  // => Result::Ok(0)  // Epoch from components
```

**Errors:**

- **TypeError**: make_time() requires 6 integers: (year, month, day, hour, minute, second) — *Fix: Pass six Int arguments*

**See also:** `make_date`, `parse_datetime`, `to_utc`

*Since v0.1.0*

---

#### `minute`

```ntnt
minute(timestamp: Int) -> Int
```

Extracts the minute from a Unix timestamp (UTC).

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** The minute as an integer (0-59)

**Examples:**

```ntnt
minute(0)  // => 0  // Epoch minute is 0
```

**Errors:**

- **TypeError**: minute() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `hour`, `second`, `to_utc`

*Since v0.1.0*

---

#### `monotonic_deadline`

```ntnt
monotonic_deadline(timeout_ms: Int) -> Result<Int, String>
```

Checked process-local deadline. Zero is immediate; negative or overflowing timeouts return Err.

**Parameters:**

- `timeout_ms` — Nonnegative timeout in milliseconds; zero is immediate.

**Examples:**

```ntnt
monotonic_deadline(1000)  // Create a deadline one second from now
```

*Since v0.5.4*

---

#### `monotonic_elapsed`

```ntnt
monotonic_elapsed(start: Int) -> Result<Int, String>
```

Elapsed monotonic milliseconds. Negative or future starts return Err.

**Parameters:**

- `start` — A previous monotonic_now result from this process.

**Examples:**

```ntnt
monotonic_elapsed(0)  // Measure milliseconds since the process-local origin
```

*Since v0.5.4*

---

#### `monotonic_now`

```ntnt
monotonic_now() -> Int
```

Nondecreasing process-local milliseconds from one Instant origin; not Unix time or cross-process persistent.

**Examples:**

```ntnt
monotonic_now()  // Read nondecreasing process-local milliseconds
```

*Since v0.5.4*

---

#### `monotonic_remaining`

```ntnt
monotonic_remaining(deadline: Int) -> Result<Int, String>
```

Remaining monotonic milliseconds, saturating at zero. Negative deadlines return Err.

**Parameters:**

- `deadline` — A nonnegative deadline from this process.

**Examples:**

```ntnt
monotonic_remaining(0)  // => Ok(0)  // Past deadline has no time remaining
```

*Since v0.5.4*

---

#### `month`

```ntnt
month(timestamp: Int) -> Int
```

Extracts the month from a Unix timestamp (UTC).

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** The month as an integer (1-12)

**Examples:**

```ntnt
month(0)  // => 1  // Epoch is January
```

**Errors:**

- **TypeError**: month() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `year`, `day`, `month_name`, `to_utc`

*Since v0.1.0*

---

#### `month_name`

```ntnt
month_name(timestamp: Int) -> String
```

Returns the full English name of the month for a timestamp (UTC).

Returns one of: "January" through "December".

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** Full month name as a string

**Examples:**

```ntnt
month_name(0)  // => "January"  // Epoch is in January
```

**Errors:**

- **TypeError**: month_name() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `month`, `weekday_name`, `year`

*Since v0.1.0*

---

#### `now`

```ntnt
now() -> Int
```

Returns the current Unix timestamp in seconds (UTC).

Provides the current wall-clock time as a Unix epoch timestamp. Use now_millis() or now_nanos() for higher precision.

**Returns:** The current Unix timestamp in seconds

**Examples:**

```ntnt
now()  // => 1700000000  // Returns current Unix timestamp (value varies)
```

**See also:** `now_millis`, `now_nanos`, `elapsed`

*Since v0.1.0*

---

#### `now_millis`

```ntnt
now_millis() -> Int
```

Returns the current Unix timestamp in milliseconds.

Higher precision variant of now(). Useful for measuring elapsed time or generating unique-ish identifiers.

**Returns:** The current Unix timestamp in milliseconds

**Examples:**

```ntnt
now_millis()  // => 1700000000000  // Returns current timestamp in ms (value varies)
```

**See also:** `now`, `now_nanos`, `elapsed`

*Since v0.1.0*

---

#### `now_nanos`

```ntnt
now_nanos() -> Int
```

Returns the current Unix timestamp in nanoseconds.

Highest precision variant of now(). May fail if the timestamp is out of range for nanosecond representation.

**Returns:** The current Unix timestamp in nanoseconds

**Examples:**

```ntnt
now_nanos()  // => 1700000000000000000  // Returns current timestamp in ns (value varies)
```

**Errors:**

- **RuntimeError**: Timestamp out of range for nanoseconds — *Fix: Use now() or now_millis() for timestamps outside nanosecond range*

**See also:** `now`, `now_millis`

*Since v0.1.0*

---

#### `parse_datetime`

```ntnt
parse_datetime(date_str: String, format_str: String) -> Result<Int, String>
```

Parses a date/time string into a Unix timestamp using the given format.

Uses strftime format directives to parse the input string. Returns a Result so parsing failures are handled gracefully without raising exceptions. The parsed datetime is treated as UTC.

**Parameters:**

- `date_str` — The date/time string to parse
- `format_str` — strftime-compatible format string

**Returns:** Result containing the Unix timestamp on success, or an error message on failure

**Examples:**

```ntnt
parse_datetime("2024-01-01 00:00:00", "%Y-%m-%d %H:%M:%S")  // => Result::Ok(1704067200)  // Parsed to timestamp
```

**Errors:**

- **TypeError**: parse_datetime() requires (date_str: String, format: String) — *Fix: Pass two String arguments*

**See also:** `parse_iso`, `format`, `make_time`

*Since v0.1.0*

---

#### `parse_iso`

```ntnt
parse_iso(iso_str: String) -> Result<Int, String>
```

Parses an ISO 8601 (RFC 3339) string into a Unix timestamp.

Accepts standard ISO 8601 datetime strings with timezone offset. Returns a Result so parsing failures are handled gracefully.

**Parameters:**

- `iso_str` — An ISO 8601 / RFC 3339 formatted string

**Returns:** Result containing the Unix timestamp on success, or an error message on failure

**Examples:**

```ntnt
parse_iso("1970-01-01T00:00:00+00:00")  // => Result::Ok(0)  // Epoch parsed from ISO
```

**Errors:**

- **TypeError**: parse_iso() requires a string — *Fix: Pass a String argument*

**See also:** `to_iso`, `parse_datetime`

*Since v0.1.0*

---

#### `second`

```ntnt
second(timestamp: Int) -> Int
```

Extracts the second from a Unix timestamp (UTC).

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** The second as an integer (0-59)

**Examples:**

```ntnt
second(0)  // => 0  // Epoch second is 0
```

**Errors:**

- **TypeError**: second() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `hour`, `minute`, `to_utc`

*Since v0.1.0*

---

#### `sleep`

```ntnt
sleep(millis: Int) -> Unit
```

Pauses execution for the specified number of milliseconds.

Blocks the current thread. Requires a non-negative value. Use sparingly in production code; primarily useful for testing, rate limiting, or animation delays.

**Parameters:**

- `millis` — Duration to sleep in milliseconds (must be >= 0)

**Returns:** Unit

**Examples:**

```ntnt
sleep(100)  // => Unit  // Pauses for 100ms
```

**Errors:**

- **TypeError**: sleep() requires an integer (milliseconds) — *Fix: Pass an Int value*
- **RuntimeError**: sleep() requires non-negative milliseconds — *Fix: Pass a value >= 0*

**See also:** `elapsed`, `now_millis`

*Since v0.1.0*

---

#### `time_ago`

```ntnt
time_ago(timestamp: Int) -> String
```

Alias of from_now(): "3 hours ago", "in 2 days", "just now".

Provided under the name most web developers reach for; identical behavior to from_now().

**Parameters:**

- `timestamp` — Unix timestamp in seconds.

**Returns:** The relative description.

**Examples:**

```ntnt
time_ago(now() - 60)  // => "1 minute ago"  // One minute back
```

**See also:** `from_now`, `now`

*Since v0.4.12*

---

#### `to_iso`

```ntnt
to_iso(timestamp: Int) -> String
```

Formats a Unix timestamp as an ISO 8601 (RFC 3339) string.

Produces a standard ISO 8601 datetime string in UTC, suitable for APIs, JSON serialization, and interoperability.

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** ISO 8601 formatted string (e.g., "1970-01-01T00:00:00+00:00")

**Examples:**

```ntnt
to_iso(0)  // => "1970-01-01T00:00:00+00:00"  // Epoch as ISO 8601
```

**Errors:**

- **TypeError**: to_iso() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `parse_iso`, `format`, `format_in`

*Since v0.1.0*

---

#### `to_timezone`

```ntnt
to_timezone(timestamp: Int, timezone: String) -> Map
```

Converts a Unix timestamp to a datetime map in the specified timezone.

Returns a map with keys: year, month, day, hour, minute, second, nanosecond, weekday, day_of_year, timestamp, timezone, offset.

**Parameters:**

- `timestamp` — Unix timestamp in seconds
- `timezone` — IANA timezone string (e.g., "America/New_York")

**Returns:** Map with datetime components in the given timezone

**Examples:**

```ntnt
to_timezone(0, "UTC").year  // => 1970  // Epoch in UTC is 1970
```

**Errors:**

- **TypeError**: to_timezone() requires (timestamp: Int, timezone: String) — *Fix: Pass an Int timestamp and a String timezone*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*
- **RuntimeError**: Invalid timezone — *Fix: Use IANA format like 'America/New_York'*

**See also:** `to_utc`, `format_in`, `list_timezones`

*Since v0.1.0*

---

#### `to_utc`

```ntnt
to_utc(timestamp: Int) -> Map
```

Converts a Unix timestamp to a UTC datetime map.

Returns a map with keys: year, month, day, hour, minute, second, nanosecond, weekday, day_of_year, timestamp, timezone, offset.

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** Map with datetime components in UTC

**Examples:**

```ntnt
to_utc(0).year  // => 1970  // Epoch is January 1, 1970
```

**Errors:**

- **TypeError**: to_utc() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `to_timezone`, `format`, `year`, `month`, `day`

*Since v0.1.0*

---

#### `weekday`

```ntnt
weekday(timestamp: Int) -> Int
```

Extracts the day of the week from a Unix timestamp (UTC).

Returns 0 for Sunday, 1 for Monday, through 6 for Saturday.

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** The weekday as an integer (0=Sunday, 6=Saturday)

**Examples:**

```ntnt
weekday(0)  // => 4  // Epoch (Jan 1, 1970) was a Thursday
```

**Errors:**

- **TypeError**: weekday() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `weekday_name`, `day`, `day_of_year`

*Since v0.1.0*

---

#### `weekday_name`

```ntnt
weekday_name(timestamp: Int) -> String
```

Returns the full English name of the weekday for a timestamp (UTC).

Returns one of: "Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday".

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** Full weekday name as a string

**Examples:**

```ntnt
weekday_name(0)  // => "Thursday"  // Epoch was a Thursday
```

**Errors:**

- **TypeError**: weekday_name() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `weekday`, `month_name`, `day`

*Since v0.1.0*

---

#### `year`

```ntnt
year(timestamp: Int) -> Int
```

Extracts the year from a Unix timestamp (UTC).

**Parameters:**

- `timestamp` — Unix timestamp in seconds

**Returns:** The year as an integer (e.g., 2024)

**Examples:**

```ntnt
year(0)  // => 1970  // Epoch year
```

**Errors:**

- **TypeError**: year() requires a timestamp — *Fix: Pass an Int timestamp*
- **RuntimeError**: Invalid timestamp — *Fix: Ensure the timestamp is a valid Unix epoch value*

**See also:** `month`, `day`, `hour`, `minute`, `second`, `to_utc`

*Since v0.1.0*

---

## std/url

URL parsing, encoding, and query string handling

```ntnt
import { parse_url, encode, encode_component } from "std/url"
```

### Functions

| Function | Description |
|----------|-------------|
| [`build_query`](#build_query) | Builds a URL query string from a map of key-value pairs. |
| [`decode`](#decode) | URL-decodes a percent-encoded string. |
| [`encode`](#encode) | URL-encodes a string, preserving URL-safe characters. |
| [`encode_component`](#encode_component) | URL-encodes a string component aggressively, safe for query parameters. |
| [`join`](#join) | Deprecated: use join_url() instead. Alias for backward compatibility. |
| [`join_url`](#join_url) | Joins a base URL with a path, handling trailing/leading slashes. |
| [`parse_query`](#parse_query) | Parses a URL query string into a map of key-value pairs. |
| [`parse_url`](#parse_url) | Parses a URL into its components: scheme, host, port, path, query, fragment. |

#### `build_query`

```ntnt
build_query(params: Map) -> String
```

Builds a URL query string from a map of key-value pairs.

Keys and values are URL-encoded using component encoding. Pairs are joined with & separators.

**Parameters:**

- `params` — Map of query parameter names to values

**Returns:** Query string like "key1=value1&key2=value2"

**Examples:**

```ntnt
build_query(map { "a": "1", "b": "2" })  // => "a=1&b=2"  // Map to query string
```

**See also:** `parse_query`, `encode_component`

*Since v0.2.0*

---

#### `decode`

```ntnt
decode(s: String) -> Result<String, String>
```

URL-decodes a percent-encoded string.

Converts %XX hex sequences back to characters and + signs to spaces. Returns Err if the string contains invalid percent encoding.

**Parameters:**

- `s` — The URL-encoded string to decode

**Returns:** Result containing the decoded string or an error

**Examples:**

```ntnt
decode("hello%20world")  // => Ok("hello world")  // Decode percent-encoded spaces
```

**See also:** `encode`, `encode_component`

*Since v0.2.0*

---

#### `encode`

```ntnt
encode(s: String) -> String
```

URL-encodes a string, preserving URL-safe characters.

Preserves characters that are safe in URLs (slashes, colons, etc.) while encoding spaces and other special characters. For encoding query parameter values, use encode_component instead.

**Parameters:**

- `s` — The string to encode

**Returns:** URL-encoded string

**Examples:**

```ntnt
encode("hello world")  // => "hello%20world"  // Encode spaces
```

**See also:** `decode`, `encode_component`

*Since v0.2.0*

---

#### `encode_component`

```ntnt
encode_component(s: String) -> String
```

URL-encodes a string component aggressively, safe for query parameters.

Unlike encode(), this encodes all non-alphanumeric characters except hyphens, underscores, periods, and tildes. Use this for query parameter keys and values.

**Parameters:**

- `s` — The string to encode

**Returns:** Aggressively URL-encoded string

**Examples:**

```ntnt
encode_component("a=b&c=d")  // => "a%3Db%26c%3Dd"  // Encode special chars
```

**See also:** `encode`, `decode`, `build_query`

*Since v0.2.0*

---

#### `join`

```ntnt
join(base: String, path: String) -> String
```

Deprecated: use join_url() instead. Alias for backward compatibility.

**Parameters:**

- `base` — The base URL
- `path` — The path to append

**Returns:** Combined URL string

**Examples:**

```ntnt
join("https://example.com", "/api")  // => "https://example.com/api"  // Deprecated: use join_url()
```

*Since v0.2.0*

---

#### `join_url`

```ntnt
join_url(base: String, path: String) -> String
```

Joins a base URL with a path, handling trailing/leading slashes.

Trims trailing slashes from the base and leading slashes from the path, then joins them with a single slash. Renamed from join() to avoid ambiguity with join() in std/string and std/path.

**Parameters:**

- `base` — The base URL
- `path` — The path to append

**Returns:** Combined URL string

**Examples:**

```ntnt
join_url("https://example.com", "/api/v1")  // => "https://example.com/api/v1"  // Join base and path
```

*Since v0.4.0*

---

#### `parse_query`

```ntnt
parse_query(query: String) -> Map<String, String>
```

Parses a URL query string into a map of key-value pairs.

Splits on & separators and = key-value delimiters. Both keys and values are URL-decoded. Keys without values get empty string values.

**Parameters:**

- `query` — The query string to parse (without leading ?)

**Returns:** Map of decoded query parameters

**Examples:**

```ntnt
parse_query("a=1&b=2")  // => map { "a": "1", "b": "2" }  // Query string to map
```

**See also:** `build_query`, `parse_url`

*Since v0.2.0*

---

#### `parse_url`

```ntnt
parse_url(url: String) -> Result<Map, String>
```

Parses a URL into its components: scheme, host, port, path, query, fragment.

Also extracts username/password from auth URLs and parses query parameters into a nested params map. The original URL is preserved as href.

**Parameters:**

- `url` — The URL string to parse

**Returns:** Result containing a map of URL components

**Examples:**

```ntnt
parse_url("https://example.com/path?q=1")  // Parse URL into components map
```

**Errors:**

- **TypeError**: parse() requires a URL string — *Fix: Pass a string*

**See also:** `build_query`, `parse_query`

*Since v0.2.0*

---

## std/validate

Declarative schema validation for forms and API payloads

```ntnt
import { schema, validate, min_value } from "std/validate"
```

### Functions

| Function | Description |
|----------|-------------|
| [`default`](#default) | Validator: supply a default when the field is absent. |
| [`matches`](#matches) | Validator: string value must match the regex pattern. |
| [`max_length`](#max_length) | Validator: string (or array) length must be <= bound. |
| [`max_value`](#max_value) | Validator: numeric value must be <= bound. |
| [`min_length`](#min_length) | Validator: string (or array) length must be >= bound. |
| [`min_value`](#min_value) | Validator: numeric value must be >= bound. |
| [`one_of`](#one_of) | Validator: value must equal one of the listed options. |
| [`schema`](#schema) | Build a validation schema from a map of field names to rule lists. |
| [`validate`](#validate) | Validate a map of input data against a schema. |

#### `default`

```ntnt
default(value: Any) -> Validator
```

Validator: supply a default when the field is absent.

The default value still runs through the remaining rules (so a string default is coerced by a later `int` rule, for example).

**Parameters:**

- `value` — The value to use when the field is missing.

**Returns:** A Validator for use in schema rules.

**Examples:**

```ntnt
schema(map { "page": [default("1"), int, min_value(1)] })  // Pagination default
```

**See also:** `schema`, `validate`

*Since v0.4.12*

---

#### `matches`

```ntnt
matches(pattern: String) -> Validator
```

Validator: string value must match the regex pattern.

**Parameters:**

- `pattern` — A regex pattern (anchor with ^...$ for full-string match).

**Returns:** A Validator for use in schema rules.

**Examples:**

```ntnt
schema(map { "phone": [matches("^\\+?[0-9]{10,15}$")] })  // Phone number format
```

**Errors:**

- **TypeError**: invalid pattern — *Fix: Check the regex syntax; remember to escape backslashes in strings*

**See also:** `one_of`, `email`, `schema`

*Since v0.4.12*

---

#### `max_length`

```ntnt
max_length(bound: Int) -> Validator
```

Validator: string (or array) length must be <= bound.

**Parameters:**

- `bound` — The inclusive maximum length in characters/elements.

**Returns:** A Validator for use in schema rules.

**Examples:**

```ntnt
schema(map { "name": [required, max_length(100)] })  // Name capped at 100 chars
```

**See also:** `min_length`, `max_value`, `schema`

*Since v0.4.12*

---

#### `max_value`

```ntnt
max_value(bound: Int | Float) -> Validator
```

Validator: numeric value must be <= bound.

Named max_value (not max) so importing it never shadows the global max() function.

**Parameters:**

- `bound` — The inclusive upper bound.

**Returns:** A Validator for use in schema rules.

**Examples:**

```ntnt
schema(map { "age": [required, int, max_value(120)] })  // Age must be at most 120
```

**See also:** `min_value`, `max_length`, `schema`

*Since v0.4.12*

---

#### `min_length`

```ntnt
min_length(bound: Int) -> Validator
```

Validator: string (or array) length must be >= bound.

**Parameters:**

- `bound` — The inclusive minimum length in characters/elements.

**Returns:** A Validator for use in schema rules.

**Examples:**

```ntnt
schema(map { "name": [required, min_length(1)] })  // Non-empty name
```

**See also:** `max_length`, `min_value`, `schema`

*Since v0.4.12*

---

#### `min_value`

```ntnt
min_value(bound: Int | Float) -> Validator
```

Validator: numeric value must be >= bound.

Named min_value (not min) so importing it never shadows the global min() function. Apply after `int`/`float` coercion in the rule list.

**Parameters:**

- `bound` — The inclusive lower bound.

**Returns:** A Validator for use in schema rules.

**Examples:**

```ntnt
schema(map { "age": [required, int, min_value(13)] })  // Age must be at least 13
```

**See also:** `max_value`, `min_length`, `schema`

*Since v0.4.12*

---

#### `one_of`

```ntnt
one_of(options: Array<Any>) -> Validator
```

Validator: value must equal one of the listed options.

**Parameters:**

- `options` — Allowed values.

**Returns:** A Validator for use in schema rules.

**Examples:**

```ntnt
schema(map { "role": [one_of(["admin", "user"])] })  // Role allow-list
```

**See also:** `matches`, `schema`

*Since v0.4.12*

---

#### `schema`

```ntnt
schema(rules: Map<String, Any>) -> Schema
```

Build a validation schema from a map of field names to rule lists.

Rules compose validators from this module (`required`, `email`, `min_value(13)`, ...), the global conversion functions (`int`, `float`, `bool`, `str`, and `trim` from std/string) for coercion, and bare functions as custom predicates. Fields are required by default; use `optional` to permit absence or `default(value)` to supply one.

**Parameters:**

- `rules` — Map of field name to a rule or array of rules.

**Returns:** A Schema for use with validate().

**Examples:**

```ntnt
schema(map { "email": [required, email] })  // Schema requiring a valid email
```

**Errors:**

- **TypeError**: field has an invalid rule — *Fix: Rules must be validators, conversion functions, or fn(value)*

**See also:** `validate`, `one_of`, `matches`, `min_value`, `min_length`

*Since v0.4.12*

---

#### `validate`

```ntnt
validate(schema: Schema, data: Map<String, Any>) -> Result<Map<String, Any>, Map<String, String>>
```

Validate a map of input data against a schema.

Returns Ok with a cleaned map (coerced values, only schema fields) when every rule passes, or Err with one human-readable message per failing field. Rules run left to right per field; the first failure wins. Coercion rules accept form-style strings: `int` turns "25" into 25.

**Parameters:**

- `schema` — A Schema from schema(), or a raw rules map.
- `data` — The input map to validate (e.g. parse_form(req)).

**Returns:** Ok(cleaned) or Err(map of field -> error message).

**Examples:**

```ntnt
validate(schema(map { "age": [required, int] }), map { "age": "25" })  // => Ok(map { "age": 25 })  // Coerces string input
```

**Errors:**

- **TypeError**: requires a map of input data — *Fix: Pass the parsed form/JSON map, not the raw request*

**Gotchas:**

- Fields are required by default — add `optional` or `default(v)` for optional fields.

**See also:** `schema`, `parse_form`, `parse_json`

*Since v0.4.12*

---

