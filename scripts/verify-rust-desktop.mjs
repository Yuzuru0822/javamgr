/** Windows-only smoke verification of an explicitly supplied Rust/Tauri executable. */
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { createHash, randomInt } from 'node:crypto'
import { appendFileSync, writeFileSync } from 'node:fs'
import { mkdir, mkdtemp, readFile, realpath, stat, writeFile } from 'node:fs/promises'
import { request } from 'node:http'
import { createServer } from 'node:net'
import { basename, dirname, isAbsolute, join, relative, resolve, sep } from 'node:path'
import { setTimeout as sleep } from 'node:timers/promises'

const usage = 'node scripts/verify-rust-desktop.mjs --exe <absolute javamgr.exe> --repo <absolute repo> [--output <evidence.json>]'
const expectedTools = [
  'batch_create_projects', 'create_project', 'delete_project', 'get_status', 'list_jdks',
  'list_mavens', 'list_projects', 'read_logs', 'restart_project', 'scan_jars', 'search_logs',
  'start_all_projects', 'start_project', 'stop_all_projects', 'stop_project', 'update_project'
].sort()
const owned = []
const reservations = new Set()
let interrupted = false
let context
process.on('SIGINT', () => { interrupted = true })
process.on('SIGTERM', () => { interrupted = true })

// All variable input travels as JSON in the helper's environment, never as PowerShell source.
const processScript = String.raw`
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$request = $env:JAVAMGR_DESKTOP_SMOKE_REQUEST | ConvertFrom-Json
function Describe($process) {
  $image = $null
  $ticks = $null
  $started = $null
  try {
    $image = $process.Path
    $time = $process.StartTime.ToUniversalTime()
    $ticks = $time.Ticks.ToString([Globalization.CultureInfo]::InvariantCulture)
    $started = $time.ToString('o')
  } catch {}
  return @{ pid = $process.Id; path = $image; startTimeTicks = $ticks; startedAt = $started }
}
function FindOwned {
  $identity = $request.identity
  $process = Get-Process -Id ([int]$identity.pid) -ErrorAction SilentlyContinue
  if ($null -eq $process) { return $null }
  $actual = Describe $process
  if (!$actual.path -or !$actual.startTimeTicks -or
      ![StringComparer]::OrdinalIgnoreCase.Equals($actual.path, [string]$identity.path) -or
      $actual.startTimeTicks -cne [string]$identity.startTimeTicks) {
    throw 'Refusing process action: executable path or creation time no longer matches.'
  }
  return $process
}
switch ($request.action) {
  'list' {
    $rows = @(Get-Process -Name 'javamgr' -ErrorAction SilentlyContinue | ForEach-Object { Describe $_ })
    ConvertTo-Json -InputObject $rows -Compress
  }
  'inspect' {
    $process = Get-Process -Id ([int]$request.pid) -ErrorAction SilentlyContinue
    if ($null -eq $process) { 'null' } else { Describe $process | ConvertTo-Json -Compress }
  }
  'listeners' {
    $ports = @($request.ports | ForEach-Object { [int]$_ })
    $rows = @(Get-NetTCPConnection -State Listen -ErrorAction Stop |
      Where-Object { $ports -contains [int]$_.LocalPort } |
      ForEach-Object { @{ port = [int]$_.LocalPort; pid = [int]$_.OwningProcess; address = $_.LocalAddress } })
    ConvertTo-Json -InputObject $rows -Compress
  }
  'close' {
    $process = FindOwned
    if ($null -eq $process) { throw 'Owned process exited before CloseMainWindow.' }
    @{ requested = $process.CloseMainWindow(); pid = $process.Id } | ConvertTo-Json -Compress
  }
  'stop' {
    $process = FindOwned
    if ($null -eq $process) { '{"alreadyExited":true}' } else {
      $process.Kill()
      if (!$process.WaitForExit(5000)) { throw 'Owned process did not exit after Kill.' }
      @{ stopped = $true; pid = $process.Id } | ConvertTo-Json -Compress
    }
  }
  default { throw 'Unknown process helper action.' }
}`

function powershell(payload) {
  return new Promise((resolveResult, reject) => {
    const child = spawn('powershell.exe', ['-NoLogo', '-NoProfile', '-NonInteractive', '-Command', processScript], {
      windowsHide: true,
      env: { ...process.env, JAVAMGR_DESKTOP_SMOKE_REQUEST: JSON.stringify(payload) },
      stdio: ['ignore', 'pipe', 'pipe']
    })
    let stdout = ''
    let stderr = ''
    const timer = setTimeout(() => {
      child.kill()
      reject(new Error(`PowerShell ${payload.action} timed out after 10s`))
    }, 10_000)
    child.stdout.on('data', chunk => { stdout += chunk.toString('utf8') })
    child.stderr.on('data', chunk => { stderr += chunk.toString('utf8') })
    child.once('error', error => { clearTimeout(timer); reject(error) })
    child.once('close', code => {
      clearTimeout(timer)
      if (code !== 0) return reject(new Error(`PowerShell ${payload.action} exited ${code}: ${stderr.trim()}`))
      try { resolveResult(JSON.parse(stdout.trim())) } catch (error) { reject(new Error(`Invalid process helper output: ${error.message}`)) }
    })
  })
}

function checkInterrupt() {
  if (interrupted) throw new Error('Verification interrupted; cleaning up owned processes')
}

async function waitFor(label, attempt, timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs
  let lastError
  while (Date.now() < deadline) {
    checkInterrupt()
    try {
      const value = await attempt()
      if (value) return value
    } catch (error) { lastError = error }
    await sleep(200)
  }
  throw new Error(`${label} timed out after ${timeoutMs}ms${lastError ? `: ${lastError.message}` : ''}`)
}

async function check(name, action) {
  checkInterrupt()
  const result = { name, startedAt: new Date().toISOString(), status: 'RUNNING' }
  context.evidence.checks.push(result)
  try {
    result.details = await action()
    result.status = 'PASS'
    process.stdout.write(`PASS ${name}\n`)
    return result.details
  } catch (error) {
    result.status = error.code === 'BLOCKED' ? 'BLOCKED' : 'FAIL'
    result.error = error.message
    throw error
  } finally { result.finishedAt = new Date().toISOString() }
}

async function reservePort() {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    const port = randomInt(49152, 65536)
    const server = createServer()
    const listening = await new Promise((resolveResult, reject) => {
      server.once('error', error => error.code === 'EADDRINUSE' || error.code === 'EACCES' ? resolveResult(false) : reject(error))
      server.listen({ port, host: '127.0.0.1', exclusive: true }, () => resolveResult(true))
    })
    if (listening) {
      reservations.add(server)
      return { port, server }
    }
  }
  throw new Error('Could not reserve an unused high loopback TCP port')
}

async function release(reservation) {
  if (!reservations.delete(reservation.server)) return
  await new Promise((resolveResult, reject) => reservation.server.close(error => error ? reject(error) : resolveResult()))
}

function http(port, path, body) {
  return new Promise((resolveResult, reject) => {
    const payload = body === undefined ? undefined : JSON.stringify(body)
    const req = request({
      host: '127.0.0.1', port, path, method: payload === undefined ? 'GET' : 'POST', agent: false,
      headers: payload === undefined ? {} : {
        'Content-Type': 'application/json', Accept: 'application/json, text/event-stream',
        'Content-Length': Buffer.byteLength(payload)
      }
    }, response => {
      const chunks = []
      let length = 0
      response.on('data', chunk => {
        length += chunk.length
        if (length > 32 * 1024 * 1024) req.destroy(new Error('HTTP response exceeds 32MiB'))
        else chunks.push(chunk)
      })
      response.once('error', reject)
      response.once('end', () => {
        clearTimeout(timer)
        resolveResult({ status: response.statusCode, headers: response.headers, body: Buffer.concat(chunks) })
      })
    })
    const timer = setTimeout(() => req.destroy(new Error(`HTTP ${path} timed out after 5s`)), 5_000)
    req.once('error', error => { clearTimeout(timer); reject(error) })
    req.end(payload)
  })
}

const initialize = id => ({
  jsonrpc: '2.0', id, method: 'initialize', params: {
    protocolVersion: '2025-11-25', capabilities: {}, clientInfo: { name: 'rust-desktop-smoke', version: '1.0.0' }
  }
})

function rpcResult(message, id) {
  assert.equal(message.jsonrpc, '2.0', 'Response must be JSON-RPC 2.0')
  assert.equal(message.id, id, 'Response ID must match the request')
  assert.equal(message.error, undefined, `JSON-RPC returned an error: ${JSON.stringify(message.error)}`)
  assert.ok(Object.hasOwn(message, 'result'), 'Response has no result')
  return message.result
}

async function mcp(port, message) {
  const response = await http(port, '/mcp', message)
  assert.equal(response.status, 200, 'MCP request must return HTTP 200')
  return rpcResult(JSON.parse(response.body.toString('utf8')), message.id)
}

async function ipc(port, channel, payload = {}) {
  const response = await http(port, `/web/api/${encodeURIComponent(channel)}`, payload)
  assert.equal(response.status, 200, `IPC ${channel} must return HTTP 200`)
  const result = JSON.parse(response.body.toString('utf8'))
  assert.equal(result.ok, true, `IPC ${channel} must return ok=true`)
  return result.data
}

function verifyTools(result) {
  assert.ok(Array.isArray(result.tools), 'tools/list must return an array')
  const names = result.tools.map(tool => tool.name).sort()
  assert.deepEqual(names, expectedTools, 'tools/list must expose the expected 16 tools')
  return names
}

async function launch(label, args = [], stdio = false) {
  const entry = { label, args, spawnedAt: new Date().toISOString(), stdout: Buffer.alloc(0), stderr: Buffer.alloc(0) }
  for (const stream of ['stdout', 'stderr']) {
    entry[`${stream}Log`] = join(context.fixture, `${label}.${stream}.log`)
    writeFileSync(entry[`${stream}Log`], '')
  }
  const child = spawn(context.exe, args, {
    cwd: context.repo, env: context.env, windowsHide: true,
    stdio: [stdio ? 'pipe' : 'ignore', 'pipe', 'pipe']
  })
  entry.child = child
  entry.pid = child.pid
  owned.push(entry)
  for (const stream of ['stdout', 'stderr']) {
    child[stream].on('data', chunk => {
      try { appendFileSync(entry[`${stream}Log`], chunk) } catch (error) { entry.captureError = error.message }
      if (entry[stream].length + chunk.length <= 4 * 1024 * 1024) entry[stream] = Buffer.concat([entry[stream], chunk])
      else entry.outputTruncated = true
    })
  }
  child.stdin?.on('error', error => { entry.stdinError = error.message })
  child.once('exit', (code, signal) => { entry.exit = { code, signal, at: new Date().toISOString() } })
  child.once('close', () => { entry.closed = true })
  await new Promise((resolveResult, reject) => {
    child.once('spawn', resolveResult)
    child.once('error', error => { entry.spawnError = error.message; reject(error) })
  })
  return entry
}

async function identify(entry) {
  assert.equal(entry.exit, undefined, `${entry.label} exited before identity verification`)
  const identity = await powershell({ action: 'inspect', pid: entry.pid })
  assert.ok(identity?.path && identity.startTimeTicks, `Cannot inspect executable path/creation time for PID ${entry.pid}`)
  assert.equal(identity.path.toLowerCase(), context.exe.toLowerCase(), 'Spawned process executable path differs')
  const delta = Date.parse(identity.startedAt) - Date.parse(entry.spawnedAt)
  assert.ok(delta >= -1500 && delta <= 1500, 'Process creation time differs from the recorded spawn')
  entry.identity = identity
  return identity
}

async function waitExit(entry, timeoutMs) {
  const exit = await waitFor(`${entry.label} exit`, () => entry.exit, timeoutMs)
  assert.equal(exit.code, 0, `${entry.label} must exit with code 0 (signal=${exit.signal})`)
  return exit
}

async function assertOwnedPorts(ports, pid) {
  const listeners = await powershell({ action: 'listeners', ports })
  for (const port of ports) {
    const rows = listeners.filter(listener => listener.port === port)
    assert.ok(rows.length > 0, `Port ${port} is not listening`)
    assert.ok(rows.every(listener => listener.pid === pid && listener.address === '127.0.0.1'), `Port ${port} is not exclusively owned by main PID ${pid} on loopback`)
  }
  return listeners
}

async function assertClosedPorts(ports) {
  const listeners = await powershell({ action: 'listeners', ports })
  assert.deepEqual(listeners, [], `Expected closed ports: ${ports.join(', ')}`)
  return { ports, listeners }
}

async function verifyRenderer(port) {
  const index = await http(port, '/')
  assert.equal(index.status, 200, 'Web root must return HTTP 200')
  assert.match(index.headers['content-type'] ?? '', /text\/html/i)
  assert.deepEqual(index.body, context.renderer.index, 'Served index differs from the requested repository build')
  const asset = await http(port, context.renderer.assetPath)
  assert.equal(asset.status, 200, 'Real renderer JavaScript must return HTTP 200')
  assert.match(asset.headers['content-type'] ?? '', /javascript/i)
  assert.deepEqual(asset.body, context.renderer.asset, 'Served JavaScript differs from the actual renderer build')
  return { indexBytes: index.body.length, indexSha256: digest(index.body), asset: context.renderer.assetPath, assetBytes: asset.body.length, assetSha256: digest(asset.body) }
}

function stdioMessages(entry, final = false) {
  assert.equal(entry.captureError, undefined, `Output capture failed: ${entry.captureError}`)
  assert.ok(!entry.outputTruncated, 'Process output exceeded the 4MiB capture bound')
  const lines = entry.stdout.toString('utf8').split('\n')
  if (!final) lines.pop()
  return lines.filter(line => line.trim()).map(line => {
    const message = JSON.parse(line)
    assert.equal(message.jsonrpc, '2.0', 'stdio stdout contains non-protocol output')
    assert.ok([101, 102].includes(message.id), 'stdio stdout contains an unexpected response/diagnostic')
    rpcResult(message, message.id)
    return message
  })
}

async function stdioRequest(entry, message) {
  assert.equal(entry.stdinError, undefined, `stdio input failed: ${entry.stdinError}`)
  entry.child.stdin.write(`${JSON.stringify(message)}\n`)
  const response = await waitFor(`stdio response ID ${message.id}`, () => {
    const result = stdioMessages(entry).find(value => value.id === message.id)
    if (entry.exit && !result) throw new Error(`stdio exited early: ${JSON.stringify(entry.exit)}`)
    return result
  }, 15_000)
  return rpcResult(response, message.id)
}

async function cleanup() {
  for (const server of reservations) await new Promise(resolveResult => server.close(resolveResult))
  reservations.clear()
  for (const entry of [...owned].reverse()) {
    const record = { label: entry.label, pid: entry.pid }
    context.evidence.cleanup.push(record)
    try {
      if (entry.exit || entry.spawnError) { record.status = 'already-exited'; continue }
      if (!entry.identity) await identify(entry)
      if (entry.label === 'main') {
        try {
          const result = await powershell({ action: 'close', identity: entry.identity })
          if (result.requested) await waitFor('cleanup main close', () => entry.exit, 5_000)
        } catch (error) { record.closeError = error.message }
      } else if (entry.child.stdin) {
        entry.child.stdin.end()
        try { await waitFor('cleanup stdio EOF', () => entry.exit, 1500) } catch {}
      }
      if (!entry.exit) record.forced = await powershell({ action: 'stop', identity: entry.identity })
      record.status = entry.exit ? 'exited' : 'stopped-by-verified-identity'
    } catch (error) {
      record.status = 'FAILED'
      record.error = error.message
      context.evidence.status = 'FAIL'
    } finally {
      entry.child.stdin?.destroy()
      entry.child.stdout.destroy()
      entry.child.stderr.destroy()
      entry.child.unref()
    }
  }
}

const digest = bytes => createHash('sha256').update(bytes).digest('hex')

async function run() {
  const args = process.argv.slice(2)
  if (args.length === 1 && args[0] === '--help') { process.stdout.write(`${usage}\n`); return }
  const options = {}
  for (let index = 0; index < args.length; index += 2) {
    const key = args[index]
    assert.ok(['--exe', '--repo', '--output'].includes(key) && args[index + 1] && !options[key], usage)
    options[key] = args[index + 1]
  }
  assert.equal(process.platform, 'win32', 'This verification is Windows-only')
  assert.ok(options['--exe'] && isAbsolute(options['--exe']) && options['--repo'] && isAbsolute(options['--repo']), usage)
  const exe = await realpath(options['--exe'])
  const repo = await realpath(options['--repo'])
  assert.equal(basename(exe).toLowerCase(), 'javamgr.exe', 'Expected the exact Rust javamgr.exe, not an installer or wrapper')
  assert.ok((await stat(exe)).isFile() && (await stat(repo)).isDirectory(), usage)
  const tmp = join(repo, '.tmp')
  await mkdir(tmp, { recursive: true })
  assert.equal((await realpath(tmp)).toLowerCase(), tmp.toLowerCase(), 'Refusing a redirected/junction .tmp directory')
  const fixture = await mkdtemp(join(tmp, 'rust-desktop-smoke-'))
  const output = options['--output'] ? resolve(options['--output']) : join(fixture, 'evidence.json')
  const roaming = join(fixture, 'roaming')
  const local = join(fixture, 'local')
  const profile = join(fixture, 'profile')
  const temp = join(fixture, 'temp')
  const data = join(roaming, 'javamgr')
  const config = join(data, 'config')
  for (const directory of [roaming, local, profile, temp, config, dirname(output)]) await mkdir(directory, { recursive: true })
  context = {
    exe, repo, fixture, output,
    env: { ...process.env, APPDATA: roaming, LOCALAPPDATA: local, USERPROFILE: profile, HOME: profile, TEMP: temp, TMP: temp, WEBVIEW2_USER_DATA_FOLDER: join(local, 'webview2') },
    evidence: {
      schemaVersion: 1, status: 'RUNNING', startedAt: new Date().toISOString(), exe, repo, fixture,
      isolation: { APPDATA: roaming, LOCALAPPDATA: local, userData: data, config, TEMP: temp },
      checks: [], cleanup: [],
      limitations: [
        'HTTP verifies real built renderer bytes; it does not inspect pixels, Vue mounting or native Tauri invoke execution.',
        'No native file dialog, tray click, Java lifecycle, signed installer or real updater installation is exercised.',
        'settings:set checks a complete bounded response, then observes host reload; internal scheduler ordering is not measured.',
        'Port reservations and preflight reduce races but cannot prevent another application starting concurrently.',
        'Cleanup targets only tracked executable PIDs with matching image and creation time; unrelated processes are never terminated.'
      ]
    }
  }
  await writeFile(output, `${JSON.stringify(context.evidence, null, 2)}\n`, { flag: 'wx' })
  process.stdout.write(`Evidence: ${output}\n`)
  try {
    await check('preflight: no existing javamgr process', async () => {
      const existing = await powershell({ action: 'list' })
      if (existing.length) {
        const error = new Error(`Existing javamgr process blocks verification: ${JSON.stringify(existing)}`)
        error.code = 'BLOCKED'
        throw error
      }
      return { existing }
    })
    await check('renderer build is available', async () => {
      const root = await realpath(join(repo, 'out', 'renderer'))
      const index = await readFile(join(root, 'index.html'))
      const html = index.toString('utf8')
      assert.match(html, /<div\b[^>]*\bid=["']app["']/i, 'Expected the Vue application root')
      const tags = html.match(/<script\b[^>]*>/gi) ?? []
      const tag = tags.find(value => /\btype=["']module["']/i.test(value) && /\bsrc=["'][^"']+\.js(?:\?[^"']*)?["']/i.test(value))
      assert.ok(tag, 'Expected a built module JavaScript asset; run the renderer build first')
      const source = tag.match(/\bsrc=["']([^"']+)["']/i)[1]
      const url = new URL(source, 'http://127.0.0.1/')
      assert.equal(url.origin, 'http://127.0.0.1', 'Renderer asset must be local')
      const assetFile = await realpath(join(root, decodeURIComponent(url.pathname)))
      const within = relative(root, assetFile)
      assert.ok(within && within !== '..' && !within.startsWith(`..${sep}`) && !isAbsolute(within), 'Renderer asset escapes its root')
      const asset = await readFile(assetFile)
      assert.ok(asset.length > 100 && !asset.toString('utf8', 0, 100).includes('<!doctype'), 'Expected actual compiled JavaScript')
      context.renderer = { index, asset, assetPath: `${url.pathname}${url.search}` }
      return { root, indexSha256: digest(index), asset: context.renderer.assetPath, assetSha256: digest(asset) }
    })
    context.evidence.exeSha256 = digest(await readFile(exe))
    const initialMcp = await reservePort()
    const initialWeb = await reservePort()
    const initial = { mcp: initialMcp.port, web: initialWeb.port }
    context.evidence.ports = { initial }
    await writeFile(join(config, 'settings.json'), JSON.stringify({
      mcpEnabled: true, mcpPort: initial.mcp, webEnabled: true, webPort: initial.web,
      closeToTray: false, exitPolicy: 'stopAll', stdoutLogDir: join(fixture, 'logs'), scanRoots: []
    }, null, 2))
    for (const file of ['projects.json', 'jdks.json', 'mavens.json']) await writeFile(join(config, file), '[]\n')
    await check('launch exact executable with isolated configuration', async () => {
      assert.deepEqual(await powershell({ action: 'list' }), [], 'A javamgr process appeared after preflight; refusing launch')
      await release(initialMcp)
      await release(initialWeb)
      context.main = await launch('main')
      return identify(context.main)
    })
    await check('MCP and Web listen on isolated ports owned by main PID', () => waitFor('initial host startup', async () => {
      assert.equal(context.main.exit, undefined, 'Main process exited during startup')
      return assertOwnedPorts([initial.mcp, initial.web], context.main.pid)
    }))
    const server = await check('HTTP initialize and exact 16-tool list', async () => {
      assert.equal((await readFile(join(data, 'mcp.port'), 'utf8')).trim(), String(initial.mcp))
      const result = await mcp(initial.mcp, initialize(1))
      assert.equal(result.serverInfo?.name, 'javamgr')
      assert.ok(typeof result.serverInfo.version === 'string' && result.serverInfo.version.length > 0)
      return { ...result.serverInfo, tools: verifyTools(await mcp(initial.mcp, { jsonrpc: '2.0', id: 2, method: 'tools/list', params: {} })) }
    })
    context.evidence.version = server.version
    await check('Web serves actual Vue index and real JavaScript asset', () => verifyRenderer(initial.web))
    await check('Web IPC version/projects/settings match isolated fixture', async () => {
      const version = await ipc(initial.web, 'app:getVersion')
      const projects = await ipc(initial.web, 'projects:list')
      const settings = await ipc(initial.web, 'settings:get')
      assert.equal(version, server.version)
      assert.deepEqual(projects, [])
      assert.equal(settings.closeToTray, false)
      assert.equal(settings.exitPolicy, 'stopAll')
      assert.equal(settings.mcpPort, initial.mcp)
      assert.equal(settings.webPort, initial.web)
      return { version, projects, settings }
    })
    await check('second instance exits and original main PID keeps serving', async () => {
      const second = await launch('second-instance')
      const exit = await waitExit(second, 10_000)
      assert.equal(context.main.exit, undefined, 'Original main process exited')
      const current = await powershell({ action: 'inspect', pid: context.main.pid })
      assert.deepEqual(current, context.main.identity, 'Original process identity changed')
      await assertOwnedPorts([initial.mcp, initial.web], context.main.pid)
      assert.equal((await mcp(initial.mcp, initialize(3))).serverInfo?.name, 'javamgr')
      assert.equal(await ipc(initial.web, 'app:getVersion'), server.version)
      return { secondPid: second.pid, exit, originalMain: current }
    })
    await check('stdio sequential responses, clean stdout and bounded EOF exit 0', async () => {
      const bridge = await launch('stdio', ['--mcp-stdio'], true)
      await identify(bridge)
      const init = await stdioRequest(bridge, initialize(101))
      assert.equal(init.serverInfo?.name, 'javamgr')
      assert.equal(init.serverInfo?.version, server.version)
      const tools = verifyTools(await stdioRequest(bridge, { jsonrpc: '2.0', id: 102, method: 'tools/list', params: {} }))
      const eofAt = new Date().toISOString()
      bridge.child.stdin.end()
      const exit = await waitExit(bridge, 5_000)
      await waitFor('stdio output pipes close', () => bridge.closed, 3_000)
      const messages = stdioMessages(bridge, true)
      assert.deepEqual(messages.map(message => message.id), [101, 102], 'Expected exactly two ordered protocol responses')
      return { pid: bridge.pid, ids: messages.map(message => message.id), tools, eofAt, exit, stdoutBytes: bridge.stdout.length, stderrBytes: bridge.stderr.length }
    })
    const nextMcp = await reservePort()
    const nextWeb = await reservePort()
    const reloaded = { mcp: nextMcp.port, web: nextWeb.port }
    context.evidence.ports.reloaded = reloaded
    await check('settings:set returns complete response within 5s', async () => {
      await assertOwnedPorts([initial.mcp, initial.web], context.main.pid)
      await release(nextMcp)
      await release(nextWeb)
      const requestedAt = new Date().toISOString()
      const saved = await ipc(initial.web, 'settings:set', { mcpPort: reloaded.mcp, webPort: reloaded.web })
      const responseReceivedAt = new Date().toISOString()
      assert.equal(saved.mcpPort, reloaded.mcp)
      assert.equal(saved.webPort, reloaded.web)
      return { requestedAt, responseReceivedAt, saved }
    })
    await check('both hosts reload, mcp.port changes and old ports close', async () => {
      await waitFor('host reload', () => assertOwnedPorts([reloaded.mcp, reloaded.web], context.main.pid))
      const result = await mcp(reloaded.mcp, initialize(4))
      assert.equal(result.serverInfo?.name, 'javamgr')
      assert.equal(result.serverInfo?.version, server.version)
      verifyTools(await mcp(reloaded.mcp, { jsonrpc: '2.0', id: 5, method: 'tools/list', params: {} }))
      assert.equal((await readFile(join(data, 'mcp.port'), 'utf8')).trim(), String(reloaded.mcp))
      assert.equal(await ipc(reloaded.web, 'app:getVersion'), server.version)
      assert.deepEqual(await ipc(reloaded.web, 'projects:list'), [])
      await verifyRenderer(reloaded.web)
      await waitFor('old host ports close', () => assertClosedPorts([initial.mcp, initial.web]), 10_000)
      const saved = JSON.parse(await readFile(join(config, 'settings.json'), 'utf8'))
      assert.equal(saved.mcpPort, reloaded.mcp)
      assert.equal(saved.webPort, reloaded.web)
      return { observedAt: new Date().toISOString(), ports: reloaded, portFile: join(data, 'mcp.port'), oldPortsClosed: initial }
    })
    await check('CloseMainWindow exits main normally and closes all host ports', async () => {
      const result = await powershell({ action: 'close', identity: context.main.identity })
      assert.equal(result.requested, true, 'CloseMainWindow failed: an interactive desktop/main window may be unavailable')
      const exit = await waitExit(context.main, 20_000)
      const ports = [initial.mcp, initial.web, reloaded.mcp, reloaded.web]
      await waitFor('all host ports close after main exit', () => assertClosedPorts(ports), 10_000)
      await assert.rejects(readFile(join(data, 'mcp.port')), { code: 'ENOENT' }, 'Normal shutdown must remove mcp.port')
      return { pid: context.main.pid, closeRequested: result.requested, exit, closedPorts: ports }
    })
    context.evidence.status = 'PASS'
  } catch (error) {
    context.evidence.status = error.code === 'BLOCKED' ? 'BLOCKED' : 'FAIL'
    context.evidence.error = { message: error.message, stack: error.stack }
    process.stderr.write(`${context.evidence.status}: ${error.message}\n`)
  } finally {
    await cleanup()
    context.evidence.processes = owned.map(({ label, pid, args, identity, spawnedAt, exit, spawnError, stdoutLog, stderrLog, outputTruncated, captureError }) => ({ label, pid, args, identity, spawnedAt, exit, spawnError, stdoutLog, stderrLog, outputTruncated, captureError }))
    if (owned.some(entry => entry.captureError || entry.outputTruncated)) {
      context.evidence.status = 'FAIL'
      context.evidence.captureError = 'At least one process output stream could not be captured completely'
    }
    context.evidence.finishedAt = new Date().toISOString()
    await writeFile(output, `${JSON.stringify(context.evidence, null, 2)}\n`)
    process.stdout.write(`${context.evidence.status}: ${output}\n`)
    process.exitCode = context.evidence.status === 'PASS' ? 0 : 1
  }
}

run().catch(error => {
  process.stderr.write(`FAIL: ${error.stack ?? error.message}\n`)
  process.exitCode = 1
})
