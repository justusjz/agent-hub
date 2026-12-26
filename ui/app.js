'use strict'
// Views: #  #m<message>  #agents  #a<agent>  #r<run>. All text goes through textContent.

const $ = id => document.getElementById(id)
const main = $('main')

function el(tag, props = {}, ...children) {
  const e = Object.assign(document.createElement(tag), props)
  e.append(...children.filter(c => c !== null && c !== undefined && c !== false))
  return e
}
const link = (href, text) => el('a', { href }, text)
const button = (text, onclick) => el('button', { type: 'button', className: 'link', onclick }, text)
const time = t => new Date(t * 1000).toLocaleString([], { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' })
const gb = a => `${a.disk.toFixed(1)} of ${a.disk_limit} GB`
const usd = x => '$' + x.toFixed(2)

async function api(path, body) {
  const r = await fetch('/api' + path, body === undefined ? {} : {
    method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body),
  })
  if (r.status === 401) { login(path === '/login'); throw new Error('Log in first') }
  const reply = await r.json().catch(() => ({}))
  if (!r.ok) throw new Error(reply.error || `The hub answered ${r.status}`)
  return reply
}

/// Runs an action, then refreshes. Errors are shown instead of lost.
async function act(f) {
  try { await f(); await show(true) } catch (e) { $('status').textContent = e.message }
}

function login(failed) {
  $('composer').hidden = true
  if (main.querySelector('.login') && !failed) return
  const password = el('input', { type: 'password', autocomplete: 'current-password', placeholder: 'Password', ariaLabel: 'Password' })
  main.replaceChildren(el('form', {
    className: 'login',
    onsubmit: e => { e.preventDefault(); act(() => api('/login', { password: password.value })) },
  }, password, el('button', {}, 'Log in'), failed && el('span', { className: 'warn' }, 'Wrong password')))
  password.focus()
}

// --- messages ---

let messages = new Map() // everything loaded so far, by id
let replyTo = new Set()

function showRefs() {
  $('refs').replaceChildren(...[...replyTo].map(id =>
    el('span', {}, `re #${id} `, button('remove', () => { replyTo.delete(id); showRefs() }))))
}

function message(m, names) {
  const mine = m.via === 'human'
  const agent = id => names?.get(id) || (names ? 'agent ' + id : 'root')
  const from = mine ? 'you' : m.from_id ? agent(m.from_id) : m.via
  const inbox = m.from_id && m.via ? ` (${m.via})` : ''
  const to = names && (m.to_url || (m.to_id ? agent(m.to_id) : 'human') + inbox)
  return el('article', { id: 'm' + m.id, className: `message ${mine ? 'mine' : ''} ${!mine && !names && !m.handled_at ? 'open' : ''}` },
    el('div', { className: 'meta' },
      link('#m' + m.id, '#' + m.id),
      el('span', {}, to ? `${from} to ${to}` : from),
      el('span', {}, time(m.created_at)),
      ...m.refs.map(r => link('#m' + r, `re #${r}`)),
      (mine || names) && !m.handled_at && el('span', {}, 'open'),
      !names && !mine && el('span', { className: 'actions' },
        !m.handled_at && button('Done', () => act(() => api(`/messages/${m.id}/done`, {}))),
        button('Reply', () => { replyTo.add(m.id); showRefs(); $('body').focus() }))),
    el('div', { className: 'text' }, m.body))
}

async function showMessages(target) {
  for (const m of await api('/messages')) messages.set(m.id, m)
  // Follow links to messages that are further back.
  while (target && !messages.has(target) && Math.min(...messages.keys()) > target) if (!await older()) break
  const list = [...messages.values()].sort((a, b) => a.id - b.id)
  const more = list.length >= 100 && button('Show older messages', () => act(older))
  if (!list.length) return [el('p', { className: 'dim' }, 'No messages yet. Tell root what you need.')]
  return [more, ...list.map(m => message(m))]
}

async function older() {
  const page = await api('/messages?before=' + Math.min(...messages.keys()))
  for (const m of page) messages.set(m.id, m)
  return page.length
}

$('composer').onsubmit = e => {
  e.preventDefault()
  act(async () => {
    const body = $('body').value
    if (!body.trim()) return
    await api('/messages', { body, refs: [...replyTo] })
    for (const id of replyTo) if (messages.has(id)) messages.get(id).handled_at = 1
    $('body').value = ''
    replyTo.clear()
    showRefs()
    followEnd = true
  })
}
$('body').onkeydown = e => { if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) $('composer').requestSubmit() }

// --- agents ---

const state = a => a.state === 'stopped' ? 'stopped' : a.running ? 'running' : 'idle'
const cell = (...c) => el('td', {}, ...c)
const table = (head, rows) => el('div', { className: 'scroll' }, el('table', {},
  el('tr', {}, ...head.map(h => el('th', {}, h))), ...rows))

async function showAgents() {
  const agents = await api('/agents')
  const rows = []
  const walk = (parent, depth) => {
    for (const a of agents.filter(a => a.parent_id === parent)) {
      const name = cell(link('#a' + a.id, a.name))
      name.style.paddingLeft = depth * 1.25 + 'rem'
      rows.push(el('tr', {}, name,
        el('td', { className: a.state === 'stopped' ? 'warn' : '' }, state(a)),
        cell(String(a.open)), cell(`${usd(a.spent)} of ${usd(a.budget)}`), cell(gb(a))))
      walk(a.id, depth + 1)
    }
  }
  walk(null, 0)
  return [table(['Agent', 'State', 'Open messages', 'Spent today (UTC)', 'Disk'], rows)]
}

const limit = (id, name, question, old) => el('button', { onclick: () => {
  const value = parseFloat(prompt(question, old))
  if (value > 0) act(() => api(`/agents/${id}/limits`, { [name]: value }))
} }, `Change ${name} limit`)

async function showAgent(id) {
  const [d, agents] = await Promise.all([api('/agents/' + id), api('/agents')])
  const a = agents.find(a => a.id === id) || d.agent
  const names = new Map(agents.map(a => [a.id, a.name]))
  names.set(id, d.agent.name)
  return [
    el('h1', {}, d.path),
    el('p', {}, el('span', { className: a.state === 'active' ? '' : 'warn' }, a.state === 'destroyed' ? 'destroyed' : state(a)),
      a.spent !== undefined && `, spent ${usd(a.spent)} of ${usd(a.budget)} today, disk ${gb(a)}`),
    a.state !== 'destroyed' && el('div', { className: 'row' },
      a.state === 'stopped'
        ? el('button', { onclick: () => act(() => api(`/agents/${id}/start`, {})) }, 'Start')
        : el('button', { onclick: () => act(() => api(`/agents/${id}/stop`, {})) }, 'Stop'),
      limit(id, 'budget', 'Budget in USD per day, including descendants:', a.budget),
      limit(id, 'disk', 'Disk limit in GB:', a.disk_limit)),
    el('h2', {}, 'Brief'), el('div', { className: 'text' }, d.agent.brief),
    d.inboxes.length > 0 && el('h2', {}, 'Inboxes'),
    d.inboxes.length > 0 && table(['Name', 'Description'], d.inboxes.map(i => el('tr', {}, cell(i.name), cell(i.description)))),
    el('h2', {}, 'Runs'), table(['Started', 'Outcome', 'Calls', 'Cost'], d.runs.map(r => el('tr', {},
      cell(link('#r' + r.id, time(r.started_at))), cell(r.outcome || 'running'), cell(String(r.calls)), cell(usd(r.cost))))),
    el('h2', {}, 'Messages, newest first'), ...d.messages.map(m => message(m, names)),
  ]
}

async function showRun(id) {
  const out = []
  for (const e of await api('/runs/' + id)) {
    for (const b of [].concat(e.body)) {
      const text = b.type === 'text' ? b.text
        : b.type === 'thinking' ? b.thinking
        : b.type === 'tool_use' ? (b.name === 'bash' ? '$ ' + b.input.command + (b.input.agent ? `\n(in ${b.input.agent})` : '') : `${b.name} ${JSON.stringify(b.input, null, 2)}`)
        : b.type === 'tool_result' ? [].concat(b.content).map(c => c.text ?? c).join('\n')
        : JSON.stringify(b)
      if (!text) continue
      out.push(el('div', { className: 'meta' }, el('span', {}, time(e.at)), el('span', { className: b.is_error ? 'warn' : '' },
        b.type === 'text' ? (e.kind === 'input' ? 'to the agent' : 'agent') : b.type.replace('_', ' '))), el('pre', {}, text))
    }
  }
  return [el('h1', {}, 'Run ' + id), ...out]
}

// --- navigation and refresh ---

let shown = ''       // the current view's data, to redraw only on changes
let followEnd = true // keep the newest message in view
let turn = 0

async function show(force) {
  const mine = ++turn
  const [, kind, id] = location.hash.match(/^#([a-z]*)(\d*)$/) || [, '', '']
  const isMessages = kind === '' || kind === 'm'
  const view = kind === 'agents' ? await showAgents() : kind === 'a' ? await showAgent(+id)
    : kind === 'r' ? await showRun(+id) : await showMessages(+id)
  if (mine !== turn) return // the user has moved on
  $('status').textContent = ''
  $('composer').hidden = !isMessages
  document.querySelectorAll('nav a').forEach(a => a.classList.toggle('here', (a.hash === '#agents') !== isMessages))
  const next = el('main', {}, ...view.filter(Boolean))
  if (!force && next.innerHTML === shown) return
  const atEnd = innerHeight + scrollY >= document.body.scrollHeight - 40
  shown = next.innerHTML
  main.replaceChildren(...next.childNodes)
  if (kind === 'm') {
    const m = $('m' + id)
    m?.classList.add('target')
    if (force === 'moved') m?.scrollIntoView({ block: 'center' })
  } else if (isMessages && (followEnd || atEnd)) scrollTo(0, document.body.scrollHeight)
  else if (force === 'moved') scrollTo(0, 0)
  followEnd = false
}

const refresh = how => show(how).catch(e => { $('status').textContent = e.message })
onhashchange = () => { followEnd = !location.hash; refresh('moved') }
setInterval(() => { if (!document.hidden) refresh() }, 3000)
refresh('moved')
