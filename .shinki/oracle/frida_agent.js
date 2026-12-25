'use strict';

// Generic Frida spawn agent for LUCA oracle captures.
// The profile is supplied by the harness at runtime; it contains only
// addresses/offsets, normalized fields, and external isolation paths.

let profile = null;
let mainModule = null;
const hookGateCounts = new Map();
const agentStartMs = Date.now();
let callSequence = 0;
const threadDepth = new Map();

function enterCallDepth(tid) {
  const next = (threadDepth.get(tid) || 0) + 1;
  threadDepth.set(tid, next);
  return next;
}

function leaveCallDepth(tid) {
  const next = (threadDepth.get(tid) || 1) - 1;
  if (next <= 0) threadDepth.delete(tid);
  else threadDepth.set(tid, next);
}

function safeString(ptr) {
  try {
    return ptr && !ptr.isNull() ? ptr.readUtf16String() : null;
  } catch (error) {
    return null;
  }
}

function safeAnsi(ptr) {
  try {
    return ptr && !ptr.isNull() ? ptr.readCString() : null;
  } catch (error) {
    return null;
  }
}

function normalizePath(value) {
  if (typeof value !== 'string') return value;
  return value.replace(/\//g, '\\');
}

function isUnder(path, root) {
  if (!path || !root) return false;
  const p = normalizePath(path).toLowerCase();
  const r = normalizePath(root).toLowerCase();
  if (p === r) return true;
  return p.startsWith(r.endsWith('\\') ? r : r + '\\');
}

function redirectPath(path) {
  if (!profile || typeof path !== 'string') return path;
  const value = normalizePath(path);
  const redirects = profile.path_redirects || [];
  for (const entry of redirects) {
    const from = normalizePath(String(entry.from || ''));
    const to = normalizePath(String(entry.to || ''));
    if (!from || !to) continue;
    const valueLower = value.toLowerCase();
    const fromLower = from.toLowerCase();
    if (valueLower === fromLower) return to;
    if (valueLower.startsWith(fromLower + '\\')) return to + value.slice(from.length);
  }
  return path;
}

function reportViolation(api, path) {
  send({
    type: 'trace',
    kind: 'violation',
    hook: api,
    fields: { path_length: path ? String(path).length : 0 }
  });
}

function guardWrite(api, path, access, creation) {
  if (!profile || !path) return false;
  const roots = profile.source_roots || [];
  let under = false;
  for (const root of roots) {
    if (isUnder(path, String(root))) { under = true; break; }
  }
  if (!under) return false;
  const writeBits = 0x40000000 | 0x10000000 | 0x2 | 0x4 | 0x10000;
  const a = (access || 0) >>> 0;
  const c = (creation || 0) >>> 0;
  const writes = (a & writeBits) !== 0 || c === 2 || c === 3 || c === 4 || c === 5;
  if (!writes) return false;
  reportViolation(api, path);
  return true;
}

function resolveExport(moduleName, exportName) {
  try {
    if (typeof Module.getGlobalExportByName === 'function') {
      const global = Module.getGlobalExportByName(exportName);
      if (global) return global;
    }
  } catch (error) {}
  try {
    if (typeof Module.getExportByName === 'function') {
      const direct = Module.getExportByName(moduleName, exportName);
      if (direct) return direct;
    }
  } catch (error) {}
  try {
    const wanted = String(moduleName || '').toLowerCase();
    const found = Process.enumerateModules().find(m => m.name.toLowerCase() === wanted);
    if (found) {
      if (typeof found.getExportByName === 'function') {
        const byName = found.getExportByName(exportName);
        if (byName) return byName;
      }
      if (typeof found.findExportByName === 'function') {
        const byFind = found.findExportByName(exportName);
        if (byFind) return byFind;
      }
    }
  } catch (error) {}
  return null;
}

function installPathRedirects() {
  if (!profile) return;

  function envTarget(name) {
    if (!name) return null;
    return (profile.env_redirects || {})[String(name).toUpperCase()] || null;
  }

  function hookEnvW() {
    let address = null;
    try { address = resolveExport('kernel32.dll', 'GetEnvironmentVariableW'); } catch (e) {}
    if (!address) return;
    Interceptor.attach(address, {
      onEnter(args) {
        this.name = safeString(args[0]);
        this.buf = args[1];
        this.size = args[2].toInt32();
        this.target = null;
      },
      onLeave(retval) {
        if (!this.name) return;
        const target = envTarget(this.name);
        if (!target) return;
        this.target = target;
        const wanted = target.length;
        try {
          if (this.buf.isNull() || this.size <= 0) {
            retval.replace(wanted + 1);
          } else if (wanted >= this.size) {
            retval.replace(wanted + 1);
          } else {
            this.buf.writeUtf16String(target);
            retval.replace(wanted);
          }
        } catch (error) {}
      }
    });
  }

  function hookEnvA() {
    let address = null;
    try { address = resolveExport('kernel32.dll', 'GetEnvironmentVariableA'); } catch (e) {}
    if (!address) return;
    Interceptor.attach(address, {
      onEnter(args) {
        this.name = safeAnsi(args[0]);
        this.buf = args[1];
        this.size = args[2].toInt32();
      },
      onLeave(retval) {
        if (!this.name) return;
        const target = envTarget(this.name);
        if (!target) return;
        const bytes = target.length;
        try {
          if (this.buf.isNull() || this.size <= 0 || bytes >= this.size) {
            retval.replace(bytes + 1);
          } else {
            this.buf.writeUtf8String(target);
            retval.replace(bytes);
          }
        } catch (error) {}
      }
    });
  }

  function patchInPlace(ptr, path) {
    if (!ptr || ptr.isNull()) return;
    const next = redirectPath(path);
    if (next === path) return;
    try { ptr.writeUtf16String(next); } catch (error) {}
  }

  function hookFolderPathW() {
    for (const name of ['SHGetFolderPathW', 'SHGetSpecialFolderPathW']) {
      let address = null;
      try { address = resolveExport('shell32.dll', name); } catch (e) {}
      if (!address) continue;
      Interceptor.attach(address, {
        onEnter(args) {
          this.buffer = name === 'SHGetFolderPathW' ? args[4] : args[1];
        },
        onLeave(retval) {
          if (name === 'SHGetFolderPathW') {
            if (retval.toInt32() !== 0) return;
          } else if (!retval.toInt32()) {
            return;
          }
          patchInPlace(this.buffer, safeString(this.buffer));
        }
      });
    }
  }

  function hookKnownFolderPath() {
    let address = null;
    try { address = resolveExport('shell32.dll', 'SHGetKnownFolderPath'); } catch (e) {}
    if (!address) return;
    let coAlloc = null;
    let coFree = null;
    try { coAlloc = resolveExport('ole32.dll', 'CoTaskMemAlloc'); } catch (e) {}
    try { coFree = resolveExport('ole32.dll', 'CoTaskMemFree'); } catch (e) {}
    const alloc = coAlloc ? new NativeFunction(coAlloc, 'pointer', ['size_t']) : null;
    const freeMem = coFree ? new NativeFunction(coFree, 'void', ['pointer']) : null;
    Interceptor.attach(address, {
      onEnter(args) {
        this.out = args[3];
      },
      onLeave(retval) {
        if (retval.toInt32() !== 0 || this.out.isNull()) return;
        try {
          const oldPtr = this.out.readPointer();
          const original = safeString(oldPtr);
          const next = redirectPath(original);
          if (!next || next === original) return;
          if (!alloc) {
            patchInPlace(oldPtr, original);
            return;
          }
          const bytes = (next.length + 1) * 2;
          const fresh = alloc(bytes);
          if (fresh.isNull()) return;
          fresh.writeUtf16String(next);
          this.out.writePointer(fresh);
          if (freeMem && oldPtr && !oldPtr.isNull()) freeMem(oldPtr);
        } catch (error) {}
      }
    });
  }

  function hookFileGuards() {
    let createFile = null;
    try { createFile = resolveExport('kernel32.dll', 'CreateFileW'); } catch (e) {}
    if (createFile) {
      Interceptor.attach(createFile, {
        onEnter(args) {
          const path = safeString(args[0]);
          const blocked = guardWrite('CreateFileW', path, args[1].toUInt32(), args[4].toUInt32());
          if (blocked) this.returnValue = ptr('-1');
        }
      });
    }
    let createDirectory = null;
    try { createDirectory = resolveExport('kernel32.dll', 'CreateDirectoryW'); } catch (e) {}
    if (createDirectory) {
      Interceptor.attach(createDirectory, {
        onEnter(args) {
          const path = safeString(args[0]);
          if (guardWrite('CreateDirectoryW', path, 0x2, 3)) this.returnValue = ptr(0);
        }
      });
    }
    let moveFile = null;
    try { moveFile = resolveExport('kernel32.dll', 'MoveFileExW'); } catch (e) {}
    if (moveFile) {
      Interceptor.attach(moveFile, {
        onEnter(args) {
          const from = safeString(args[0]);
          const to = safeString(args[1]);
          if (guardWrite('MoveFileExW', from, 0x2, 3) || guardWrite('MoveFileExW', to, 0x2, 3)) {
            this.returnValue = ptr(0);
          }
        }
      });
    }
    for (const name of ['CopyFileW', 'DeleteFileW']) {
      let address = null;
      try { address = resolveExport('kernel32.dll', name); } catch (e) {}
      if (!address) continue;
      Interceptor.attach(address, {
        onEnter(args) {
          const path = safeString(args[0]);
          if (guardWrite(name, path, 0x2, 3)) this.returnValue = ptr(0);
        }
      });
    }
  }

  hookEnvW();
  hookEnvA();
  hookFolderPathW();
  hookKnownFolderPath();
  hookFileGuards();
}

function resolveArgument(ctx, register) {
  if (!register) return ptr(0);
  const aliases = {
    eax: 'rax', ax: 'rax', al: 'rax',
    ebx: 'rbx', bx: 'rbx', bl: 'rbx',
    ecx: 'rcx', cx: 'rcx', cl: 'rcx',
    edx: 'rdx', dx: 'rdx', dl: 'rdx',
    esi: 'rsi', edi: 'rdi',
    r8d: 'r8', r9d: 'r9', r10d: 'r10', r11d: 'r11',
    r12d: 'r12', r13d: 'r13', r14d: 'r14', r15d: 'r15'
  };
  let key = String(register).toLowerCase();
  if (aliases[key]) key = aliases[key];
  if (ctx && ctx[key] !== undefined && ctx[key] !== null) {
    return ctx[key];
  }
  return ptr(0);
}

function readField(base, spec) {
  try {
    let offset = 0;
    let type = 'u32';
    if (typeof spec === 'number') {
      offset = spec;
    } else if (spec && typeof spec === 'object') {
      offset = Number(spec.offset || 0);
      type = String(spec.type || 'u32').toLowerCase();
    }
    const address = base.add(offset);
    switch (type) {
      case 'u8': return address.readU8();
      case 'i8': return address.readS8();
      case 'u16': return address.readU16();
      case 'i16': return address.readS16();
      case 'u32': return address.readU32();
      case 'i32': return address.readS32();
      case 'u64': return address.readU64().toString();
      case 'i64': return address.readS64().toString();
      case 'f32': return address.readFloat();
      case 'f64': return address.readDouble();
      case 'ptr': return address.readPointer().toString();
      case 'utf16':
      case 'string':
        return address.readUtf16String();
      default: return address.readU32();
    }
  } catch (error) {
    return null;
  }
}

function captureFields(base, spec) {
  const fields = {};
  if (!base || base.isNull() || !spec) return fields;
  if (Array.isArray(spec)) {
    const names = [];
    for (const entry of spec) {
      if (entry && typeof entry === 'object') {
        names.push([String(entry.name || 'field'), entry]);
      }
    }
    for (const pair of names) fields[pair[0]] = readField(base, pair[1]);
  } else if (typeof spec === 'object') {
    for (const [name, entry] of Object.entries(spec)) {
      fields[name] = readField(base, entry);
    }
  }
  return fields;
}

function readSafeString(ptr, wide) {
  if (!ptr || ptr.isNull()) return null;
  try {
    return wide ? ptr.readUtf16String() : ptr.readCString();
  } catch (error) {
    return null;
  }
}

function fnv1a32(value) {
  const text = String(value || '').toLowerCase();
  let hash = 0x811c9dc5;
  for (let i = 0; i < text.length; i++) {
    hash ^= text.charCodeAt(i);
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return hash >>> 0;
}

function readArgumentNumber(raw, kind) {
  try {
    if (kind === 'ptr') return raw.toString();
    if (kind === 'i32') return raw.toInt32();
    if (kind === 'f32') return raw.toFloat32 ? raw.toFloat32() : Number(raw);
    if (kind === 'u64') return raw.toUInt64 ? raw.toUInt64().toString() : raw.toString();
    return raw.toUInt32();
  } catch (error) {
    return null;
  }
}

function captureGlobals(spec) {
  const fields = {};
  if (!spec || !mainModule) return fields;
  for (const [name, entry] of Object.entries(spec)) {
    const offset = entry && typeof entry === 'object' ? Number(entry.rva || 0) : Number(entry || 0);
    const type = entry && typeof entry === 'object' ? String(entry.type || 'u32') : 'u32';
    fields[name] = readField(mainModule.base.add(offset), { offset: 0, type });
  }
  return fields;
}

function installApiHooks() {
  if (!profile || !Array.isArray(profile.api_hooks)) return;
  for (const spec of profile.api_hooks) {
    if (!spec || !spec.module || !spec.export) continue;
    let address = null;
    try { address = resolveExport(spec.module, spec.export); } catch (e) {}
    if (!address) {
      send({ type: 'trace', payload: { kind: 'hook_error', hook: spec.id || spec.export, fields: { missing_export: 1 } } });
      continue;
    }
    let sampleCount = 0;
    Interceptor.attach(address, {
      onEnter(args) {
        sampleCount += 1;
        const every = Number(spec.sample_every || 1);
        this.sampled = every <= 1 || sampleCount % every === 1;
        this.callId = ++callSequence;
        this.traceTid = Process.getCurrentThreadId();
        this.traceDepth = enterCallDepth(this.traceTid);
        this.path = null;
        this.memoryBases = {};
        if (!this.sampled) return;
        const fields = { phase: 'enter' };
        for (const entry of spec.string_fields || []) {
          const raw = args[Number(entry.index || 0)];
          const text = readSafeString(raw, entry.wide !== false);
          this.path = this.path || text;
          fields[String(entry.name || 'string') + '_len'] = text ? text.length : 0;
          fields[String(entry.name || 'string') + '_hash'] = text ? fnv1a32(text) : 0;
          if (entry.guard_write) {
            const accessRaw = entry.access_index !== undefined ? args[Number(entry.access_index)] : null;
            const creationRaw = entry.creation_index !== undefined ? args[Number(entry.creation_index)] : null;
            const access = accessRaw ? accessRaw.toUInt32() : 0x2;
            const creation = creationRaw ? creationRaw.toUInt32() : 3;
            if (guardWrite('api:' + spec.export, text, access, creation)) {
              this.blocked = true;
            }
          }
        }
        for (const entry of spec.number_fields || []) {
          fields[String(entry.name || 'arg')] = readArgumentNumber(args[Number(entry.index || 0)], entry.kind || 'u32');
        }
        for (const entry of spec.memory_fields || []) {
          try {
            const base = args[Number(entry.index || 0)];
            this.memoryBases[entry.index] = base;
            if (base && !base.isNull() && !entry.on_leave) {
              fields[String(entry.name || 'field')] = readField(base, entry);
            }
          } catch (error) {}
        }
        send({
          type: 'trace',
          payload: {
            kind: 'call',
            hook: spec.id || spec.export,
            call_id: this.callId,
            thread_id: this.traceTid,
            call_depth: this.traceDepth,
            fields
          }
        });
      },
      onLeave(retval) {
        if (typeof this.traceTid === 'number') leaveCallDepth(this.traceTid);
        if (!this.sampled) return;
        const fields = {
          phase: 'leave',
          return_value: retval && retval.toString ? retval.toString() : null
        };
        for (const entry of spec.memory_fields || []) {
          if (!entry.on_leave) continue;
          try {
            const base = this.memoryBases && this.memoryBases[entry.index];
            if (base && !base.isNull()) fields[String(entry.name || 'field')] = readField(base, entry);
          } catch (error) {}
        }
        send({
          type: 'trace',
          payload: {
            kind: 'call',
            hook: spec.id || spec.export,
            call_id: this.callId,
            thread_id: this.traceTid,
            call_depth: this.traceDepth,
            fields
          }
        });
        if (this.blocked) this.returnValue = ptr('-1');
      }
    });
  }
}

function installProfileHooks() {
  if (!profile || !profile.functions) return;
  if (!mainModule) {
    try {
      const modules = Process.enumerateModules();
      const wanted = String(profile.module_name || '').toLowerCase();
      mainModule = modules.find(m => wanted && m.name.toLowerCase() === wanted) || modules[0] || null;
    } catch (error) {
      mainModule = null;
    }
  }
  if (!mainModule) return;
  const base = mainModule.base;
  for (const [hookId, spec] of Object.entries(profile.functions)) {
    if (!spec || typeof spec.rva === 'undefined') continue;
    const address = base.add(Number(spec.rva));
    let hookCallCount = 0;
    let hookEmitted = 0;
    try {
      Interceptor.attach(address, {
        onEnter(args) {
          hookCallCount += 1;
          callSequence += 1;
          this.traceTid = Process.getCurrentThreadId();
          this.traceDepth = enterCallDepth(this.traceTid);
          if (spec.is_gate) {
            hookGateCounts.set(hookId, (hookGateCounts.get(hookId) || 0) + 1);
          }
          const every = Number(spec.sample_every || 1);
          this.sampled = every <= 1 || hookCallCount % every === 1;
          if (spec.gate_hook && !(hookGateCounts.get(String(spec.gate_hook)) > 0)) this.sampled = false;
          if (spec.min_ms && Date.now() - agentStartMs < Number(spec.min_ms)) this.sampled = false;
          if (this.sampled && spec.max_calls) {
            hookEmitted += 1;
            if (hookEmitted > Number(spec.max_calls)) this.sampled = false;
          }
          if (!this.sampled) return;
          const entry = {
            kind: 'call',
            hook: hookId,
            call_id: callSequence,
            thread_id: this.traceTid,
            call_depth: this.traceDepth,
            fields: { phase: 'enter' }
          };
          const argNames = spec.args || [];
          for (let i = 0; i < argNames.length && i < args.length; i++) {
            const raw = args[i];
            entry.fields[String(argNames[i])] = raw && raw.toString ? raw.toString() : null;
          }
          for (const [name, argument] of Object.entries(spec.numeric_args || {})) {
            const raw = resolveArgument(this.context, argument.reg || argument.register);
            entry.fields[name] = readArgumentNumber(raw, argument.kind || 'u32');
          }
          if (spec.this) {
            this.thisPtr = resolveArgument(this.context, spec.this);
            if (!this.thisPtr.isNull()) {
              entry.fields.this = this.thisPtr.toString();
              Object.assign(entry.fields, captureFields(this.thisPtr, spec.fields || spec.capture_fields));
            }
          }
          Object.assign(entry.fields, captureGlobals(spec.globals));
          send({ type: 'trace', payload: entry });
        },
        onLeave(retval) {
          if (typeof this.traceTid === 'number') leaveCallDepth(this.traceTid);
          if (spec.is_gate) {
            hookGateCounts.set(hookId, Math.max(0, (hookGateCounts.get(hookId) || 1) - 1));
          }
          if (!this.sampled) return;
          const entry = {
            kind: 'call',
            hook: hookId,
            call_id: callSequence,
            thread_id: this.traceTid,
            call_depth: this.traceDepth,
            fields: { phase: 'leave', return_value: retval && retval.toString ? retval.toString() : null }
          };
          if (spec.this && this.thisPtr && !this.thisPtr.isNull()) {
            Object.assign(entry.fields, captureFields(this.thisPtr, spec.fields || spec.capture_fields));
          }
          Object.assign(entry.fields, captureGlobals(spec.globals));
          send({ type: 'trace', payload: entry });
        }
      });
    } catch (error) {
      send({ type: 'trace', kind: 'hook_error', hook: hookId, fields: { rva: Number(spec.rva) } });
    }
  }
}

rpc.exports = {
  init: function (config) {
    profile = config || {};
    const modules = Process.enumerateModules();
    const wanted = String(profile.module_name || '').toLowerCase();
    mainModule = modules.find(m => wanted && m.name.toLowerCase() === wanted) || modules[0] || null;
    installPathRedirects();
    installApiHooks();
    installProfileHooks();
    send({
      type: 'trace',
      payload: {
        kind: 'session_start',
        hook: 'frida_agent',
        thread_id: Process.getCurrentThreadId(),
        call_depth: 0,
        fields: {
          pid: Process.id,
          arch: Process.arch,
          main_module_base: mainModule ? mainModule.base.toString() : null
        }
      }
    });
    return { ok: true, modules: modules.length };
  }
};
