// Evaluated inside the VM before the script. Evaluates to a function
// (native, names, hint) => { show, describe, settle }, where `native` holds the host bridge. The bridge stays in this
// closure, so the script reaches the host only through the globals defined here.
(function (native, names, hint) {
	"use strict";
	const { call, out, storeGet, storeSet } = native;
	const stringify = JSON.stringify;
	const parse = JSON.parse;
	const ErrorCtor = Error;
	const TypeErrorCtor = TypeError;
	const keys = Object.keys;
	const create = Object.create;
	const defineProperty = Object.defineProperty;
	const PromiseCtor = Promise;
	const ProxyCtor = Proxy;

	function show(value) {
		if (typeof value === "string") return value;
		try {
			const json = stringify(value, null, 2);
			if (json !== undefined) return json;
		} catch (_) {}
		try {
			return String(value);
		} catch (_) {
			return "[unprintable value]";
		}
	}

	function compact(value) {
		try {
			const json = stringify(value);
			if (json !== undefined) return json;
		} catch (_) {}
		return show(value);
	}

	const globals = globalThis;
	globals.text = (value) => {
		out(show(value));
	};
	const log = (...args) => {
		out(args.map(show).join(" "));
	};
	globals.console = { log, info: log, warn: log, error: log };

	globals.store = (key, value) => {
		if (typeof key !== "string") throw new TypeErrorCtor("store: key must be a string");
		if (value === undefined) return storeSet(key, undefined);
		const json = stringify(value);
		if (json === undefined) throw new TypeErrorCtor("store: value is not JSON-serializable");
		storeSet(key, json);
	};
	globals.load = (key) => {
		if (typeof key !== "string") throw new TypeErrorCtor("load: key must be a string");
		const json = storeGet(key);
		return json === undefined ? undefined : parse(json);
	};
	// Keep the original synchronous index; detailed lookups use the host's catalog.
	globals.api = (...args) => args.length ? invoke("@api", { names: args.flat() }) : names.slice();

	// A host call starts on the host and returns a pending promise. The engine calls `settle`
	// with the call's id and JSON reply when the answer arrives. A plain object keeps the
	// waiting calls out of reach of replaced Map methods.
	const waiting = create(null);
	function invoke(name, args) {
		const site = new ErrorCtor().stack;
		return new PromiseCtor((resolve, reject) => {
			const json = stringify(args);
			const id = call(name, json === undefined ? "null" : json);
			waiting[id] = { resolve, reject, site };
		});
	}

	// Own properties are defined, not assigned: a script that froze Error.prototype or
	// Object.prototype would otherwise make the assignments throw. Whatever still fails rejects
	// this one promise with a plain error, so one call cannot break the settlement of others.
	function own(target, key, value, enumerable) {
		// A descriptor without a prototype: an inherited `get` or `set` (from a script that added
		// one to Object.prototype) would otherwise turn it into an invalid accessor descriptor.
		const descriptor = create(null);
		descriptor.value = value;
		descriptor.writable = true;
		descriptor.configurable = true;
		descriptor.enumerable = enumerable;
		defineProperty(target, key, descriptor);
	}

	function settle(id, replyJson) {
		const entry = waiting[id];
		delete waiting[id];
		if (entry === undefined) return;
		try {
			const reply = parse(replyJson);
			if (reply.ok) return entry.resolve(reply.value);
			const error = new ErrorCtor(reply.message);
			own(error, "name", reply.name, false);
			for (const key of keys(reply.fields)) {
				if (key !== "name" && key !== "message" && key !== "stack") own(error, key, reply.fields[key], true);
			}
			// Keeps the line of the call; the rejection itself is raised from a job.
			own(error, "stack", entry.site, false);
			entry.reject(error);
		} catch (_) {
			entry.reject(new ErrorCtor("the host reply could not be delivered"));
		}
	}

	// `<namespace>.*`: the host knows the namespace but not its tools yet, so any member can be called and
	// the host says whether it exists. `then` and `toJSON` are left out: they make a value special to
	// promises and to JSON, and are read without anybody asking for a tool.
	function open(namespace) {
		return new ProxyCtor(create(null), {
			get: (_, key) =>
				typeof key !== "string" || key === "then" || key === "toJSON"
					? undefined
					: (args) => invoke(namespace + "." + key, args),
		});
	}

	const tools = create(null);
	for (const name of names) {
		const path = name.split(".");
		const whole = path[path.length - 1] === "*";
		if (whole) path.pop();
		let node = tools;
		let reachable = true;
		for (const part of path.slice(0, -1)) {
			if (node[part] === undefined) node[part] = create(null);
			node = node[part];
			if (typeof node !== "object") {
				reachable = false;
				break;
			}
		}
		const leaf = path[path.length - 1];
		if (reachable && node[leaf] === undefined) node[leaf] = whole ? open(path.join(".")) : (args) => invoke(name, args);
	}
	globals.tools = tools;

	for (const name of [
		"require",
		"process",
		"fs",
		"Buffer",
		"fetch",
		"setTimeout",
		"setInterval",
		"setImmediate",
		"clearTimeout",
		"clearInterval",
	]) {
		defineProperty(globals, name, {
			get() {
				throw new ErrorCtor("`" + name + "` is not available: this script is not Node. " + hint);
			},
			set() {},
			configurable: true,
		});
	}

	function describe(e) {
		if (!(e instanceof ErrorCtor)) {
			return { name: "Error", message: "threw non-Error value: " + compact(e), stack: "", fields: {} };
		}
		const fields = {};
		for (const key of keys(e)) {
			if (key !== "name" && key !== "message" && key !== "stack") fields[key] = e[key];
		}
		let fieldsJson;
		try {
			fieldsJson = stringify(fields);
		} catch (_) {}
		return {
			name: String(e.name),
			message: String(e.message),
			stack: String(e.stack),
			fields: fieldsJson === undefined ? {} : parse(fieldsJson),
		};
	}

	// The host decides success or failure from the script promise's native state and only asks
	// these helpers for text, so replacing built-ins can at most turn a success into a failure.
	return { show, describe: (e) => stringify(describe(e)), settle };
})
