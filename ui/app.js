'use strict'
// Views: #  #m<message>  #c<call>  #agents  #a<agent>  #r<run>  #f<agent>/<file>  #d<message>/<file id>  #models. All text goes through textContent.

const $ = id => document.getElementById(id)
const main = $('main')

function el(tag, props = {}, ...children) {
  const e = Object.assign(document.createElement(tag), props)
  e.append(...children.filter(c => c !== null && c !== undefined && c !== false))
  return e
}
const div = (className, ...children) => el('div', { className }, ...children)
const link = (href, text) => el('a', { href }, text)
const button = (text, onclick, className = 'link') => el('button', { type: 'button', className, onclick }, text)
const clock = t => new Date(t * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
const time = t => new Date(t * 1000).toLocaleString([], { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' })
const usd = x => '$' + x.toFixed(2)

function day(t) {
  const midnight = new Date().setHours(0, 0, 0, 0)
  const days = Math.round((midnight - new Date(t * 1000).setHours(0, 0, 0, 0)) / 86400000)
  return days === 0 ? 'Today' : days === 1 ? 'Yesterday' : new Date(t * 1000).toLocaleDateString([], { weekday: 'long', month: 'long', day: 'numeric' })
}

/// A bar that shows how much of a limit is used.
function meter(used, limit) {
  const share = Math.min(1, used / limit)
  const fill = el('i')
  fill.style.width = share * 100 + '%'
  return el('span', { className: 'meter' + (share > .8 ? ' high' : '') }, fill)
}

const size = bytes => bytes < 1000 ? bytes + ' bytes' : bytes < 1e6 ? (bytes / 1000).toFixed(1) + ' KB' : (bytes / 1e6).toFixed(1) + ' MB'

let toastTimer
/// Without a duration, it stays until the next one.
function toast(text, { bad = false, seconds = 5 } = {}) {
  clearTimeout(toastTimer)
  $('toast').textContent = text
  $('toast').className = text ? 'on' + (bad ? ' bad' : '') : ''
  if (text && seconds) toastTimer = setTimeout(() => toast(''), seconds * 1000)
}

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
  try { await f(); await show(true) } catch (e) { if (e.message !== 'Log in first') toast(e.message, { bad: true }) }
}

function login(failed) {
  $('composer').hidden = $('today').hidden = true
  document.body.classList.add('out')
  if (main.querySelector('.login') && !failed) return
  const password = el('input', { type: 'password', autocomplete: 'current-password', placeholder: 'Password', ariaLabel: 'Password' })
  wasHome = false
  main.replaceChildren(el('form', {
    className: 'login card',
    onsubmit: e => { e.preventDefault(); act(async () => { await api('/login', { password: password.value }); document.body.classList.remove('out') }) },
  }, el('h1', {}, 'Welcome back'), password, el('button', { className: 'primary' }, 'Log in'), failed && el('span', { className: 'warn' }, 'Wrong password')))
  password.focus()
}

// --- formatted text ---

/// The Markdown that models like to write, as elements. Never HTML, because agents are not trusted.
/// A line break in a message is meant as one. In a document, it is often only where an editor wrapped the line.
function markdown(text, { wrapped = false, depth = 0 } = {}) {
  const out = []
  const lines = text.split(/\r?\n/)
  const cells = l => l.trim().replace(/^\||\|$/g, '').split('|').map(c => c.trim())
  for (let i = 0; i < lines.length;) {
    const l = lines[i]
    let m
    if (/^\s*```/.test(l)) {
      const code = []
      for (i++; i < lines.length && !/^\s*```/.test(lines[i]); i++) code.push(lines[i])
      i++
      out.push(el('pre', {}, code.join('\n')))
    } else if ((m = l.match(/^(#{1,6}) (.*)/))) {
      out.push(el('h3', { className: 'level' + m[1].length }, ...inline(m[2])))
      i++
    } else if (/^ {0,3}([-*_])( *\1){2,} *$/.test(l)) {
      out.push(el('hr'))
      i++
    } else if (depth < 5 && /^ {0,3}>/.test(l)) {
      const quote = []
      for (; i < lines.length && /^ {0,3}>/.test(lines[i]); i++) quote.push(lines[i].replace(/^ {0,3}> ?/, ''))
      out.push(el('blockquote', {}, markdown(quote.join('\n'), { wrapped, depth: depth + 1 })))
    } else if (l.includes('|') && /^[\s|:-]*-[\s|:-]*$/.test(lines[i + 1] || '') && lines[i + 1].includes('|')) {
      const rows = [el('tr', {}, ...cells(l).map(c => el('th', {}, ...inline(c))))]
      for (i += 2; i < lines.length && lines[i].includes('|'); i++) rows.push(el('tr', {}, ...cells(lines[i]).map(c => el('td', {}, ...inline(c)))))
      out.push(div('scroll', el('table', {}, ...rows)))
    } else if (/^\s*([-*•]|\d+[.)]) /.test(l)) {
      const ordered = /^\s*\d/.test(l)
      const list = el(ordered ? 'ol' : 'ul', ordered ? { start: parseInt(l) } : {})
      for (; i < lines.length && (m = lines[i].match(/^(\s*)(?:([-*•])|\d+[.)]) (.*)/)) && (m[1] || !m[2] === ordered); i++) {
        const item = el('li', {}, ...inline(m[3]))
        if (m[1].length > 1) item.className = 'nested'
        if (ordered && m[2]) item.classList.add('bullet')
        else if (ordered) item.value = parseInt(lines[i])
        // The rest of an item that goes over several lines
        for (; /^\s+\S/.test(lines[i + 1] || '') && !/^\s*(```|([-*•]|\d+[.)]) )/.test(lines[i + 1]); i++) item.append(' ', ...inline(lines[i + 1].trim()))
        list.append(item)
      }
      out.push(list)
    } else if (!l.trim()) i++
    else {
      const p = el('p', {}, ...inline(l))
      for (i++; i < lines.length && lines[i].trim() && !/^\s*(```|[-*•] |\d+[.)] |#{1,6} |\|| {0,3}>| {0,3}([-*_])( *\2){2,} *$)/.test(lines[i]); i++) {
        p.append(wrapped && !/( {2}|\\)$/.test(lines[i - 1]) ? ' ' : el('br'), ...inline(lines[i]))
      }
      out.push(p)
    }
  }
  return div('text rich', ...out)
}

function inline(text) {
  const out = []
  let end = 0
  for (const m of text.matchAll(/`([^`]+)`|\*\*(.+?)\*\*|\[([^\]]+)\]\((https?:[^\s)]+)\)|(https?:\/\/[^\s<>"]*[^\s<>".,;:!?)\]'])|(?<![\w*])\*([^\s*](?:[^*]*[^\s*])?)\*(?![\w*])/g)) {
    out.push(text.slice(end, m.index))
    end = m.index + m[0].length
    const to = m[4] || m[5]
    out.push(m[1] ? el('code', {}, m[1]) : m[2] ? el('b', {}, ...inline(m[2])) : m[6] ? el('i', {}, m[6])
      : el('a', { href: to, target: '_blank', rel: 'noreferrer' }, m[3] || to))
  }
  out.push(text.slice(end))
  return out.filter(x => x !== '')
}

// --- messages ---

let replyTo = new Map() // what the next message refers to: how it begins, by id

/// The beginning of a message on one line, without its formatting.
const begin = (text, length = 60) => { const line = text.replace(/\*\*|`|^#+ /gm, '').replace(/\s+/g, ' ').trim(); return line.length > length ? line.slice(0, length) + ' …' : line }

function showRefs() {
  $('refs').replaceChildren(...[...replyTo].map(([id, text]) =>
    el('span', { className: 'chip', title: '#' + id }, el('span', { className: 'cut' }, 'About: ' + text), button('✕', () => { replyTo.delete(id); showRefs() }))))
}

/// Writes about a message in the big box, which can also send files.
function replyBelow(m, text = '') {
  replyTo.set(m.id, begin(m.body || 'attachments'))
  showRefs()
  if (text) $('body').value = [$('body').value, text].filter(Boolean).join('\n')
  grow()
  $('body').focus()
}

/// Whether the hub can show a file itself. Everything else is only for downloading.
const isDocument = f => !f.folder && /\.(md|markdown)$/i.test(f.name) && f.size <= 500_000
// What you sent is a tar file, and what you get is a zip file.
const download = (f, mine) => ({ download: '', href: `/api/files/${f.id}/${encodeURIComponent(f.name + (f.folder ? mine ? '.tar' : '.zip' : ''))}` })

/// The text, images and files of a message.
function content(m) {
  const mine = m.via === 'human'
  return [
    m.body && (mine ? div('text', m.body) : markdown(m.body)),
    m.images.length > 0 && div('images', ...m.images.map(name => {
      const src = '/api/images/' + name
      return el('a', { href: src, target: '_blank' }, el('img', { src, alt: 'Image in message #' + m.id }))
    })),
    m.files.length > 0 && div('chips', ...m.files.map(f => {
      const parts = [el('b', {}, f.name + (f.folder ? '/' : '')), el('span', {}, size(f.size))]
      return !f.kept ? el('span', { className: 'chip file' }, ...parts)
        : el('a', { className: 'chip file', ...isDocument(f) ? { href: `#d${m.id}/${f.id}` } : download(f, mine) }, ...parts)
    })),
    m.secrets.length > 0 && div('chips', ...m.secrets.map((s, i) => el('span', { className: 'chip file' }, el('b', {}, s.name || `Secret ${i + 1}`), s.name && el('span', {}, 'secret')))),
  ]
}

/// A message in the records of an agent, or on its own page. What needs the human is on cards instead.
function message(m, names) {
  const mine = m.via === 'human'
  const agent = id => names.get(id) || 'agent ' + id
  const from = mine ? 'you' : m.from_id ? agent(m.from_id) : m.via
  const inbox = m.from_id && m.via ? ` (${m.via})` : ''
  const to = m.to_url || (m.to_id ? agent(m.to_id) : 'you') + inbox
  return el('article', { id: 'm' + m.id, className: `message ${mine ? 'mine' : ''}` },
    div('meta', el('b', {}, `${from} → ${to}`), ...m.refs.map(r => link('#m' + r, `↩ #${r}`)),
      m.question && el('span', { className: 'chip' }, 'question'), !m.handled_at && el('span', { className: 'chip' }, 'open')),
    ...content(m),
    m.question?.options.length > 0 && el('ul', {}, ...m.question.options.map(o => el('li', {}, o))),
    div('meta foot', link('#m' + m.id, '#' + m.id), el('span', {}, time(m.created_at))))
}

// --- home ---

// There is no conversation to scroll through. Home has what waits for the human, and root knows the rest.

let drafts = new Map() // answers that are not sent yet, by the id of the question: { text, chosen }
let desk = { questions: [], news: [] }
let answering = new Set() // on their way to the hub

const draft = id => { if (!drafts.has(id)) drafts.set(id, { text: '', chosen: new Set() }); return drafts.get(id) }

/// What a card refers to, because nobody remembers what "yes, that works" is about.
const about = m => m.about.map(a => link('#m' + a.id, `${a.mine ? 'You' : 'Before'}: ${begin(a.text, 140) || 'attachments'}`)).map(a => { a.className = 'about'; return a })

const when = t => day(t) === 'Today' ? clock(t) : time(t)
const origin = m => div('meta', el('b', {}, m.from_id ? 'root' : m.via), link('#m' + m.id, '#' + m.id), el('span', { title: time(m.created_at) }, when(m.created_at)))

function answer(m, body) {
  if (answering.has(m.id)) return
  answering.add(m.id)
  act(async () => {
    await api('/messages', { body, refs: [m.id] })
    drafts.delete(m.id)
    toast('Answered')
  }).finally(() => answering.delete(m.id))
}

function questionCard(m) {
  const { options, multiple, urgent } = m.question
  const d = draft(m.id)
  const send = () => {
    const body = [options.filter(o => d.chosen.has(o)).join('\n'), d.text.trim()].filter(Boolean).join('\n\n')
    if (body) answer(m, body)
    else text.focus()
  }
  const text = el('textarea', {
    rows: 1, value: d.text, placeholder: options.length ? 'Something else, or a comment' : 'Your answer', ariaLabel: 'Answer to #' + m.id,
    oninput: () => { d.text = text.value },
    onkeydown: e => { if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) send() },
  })
  const buttons = options.map(o => button(o, () => {
    const on = !d.chosen.has(o)
    if (!multiple) d.chosen.clear()
    if (on) d.chosen.add(o)
    else d.chosen.delete(o)
    buttons.forEach((b, i) => { b.ariaPressed = String(d.chosen.has(options[i])) })
  }, 'option'))
  buttons.forEach((b, i) => { b.ariaPressed = String(d.chosen.has(options[i])) })
  return el('article', { id: 'm' + m.id, className: 'card question' + (urgent ? ' urgent' : '') },
    origin(m), ...about(m), ...content(m),
    buttons.length > 0 && div('options', multiple && el('small', {}, 'You can choose several'), ...buttons), text,
    div('actions',
      button('You decide', () => answer(m, 'You decide.')),
      button('Drop', () => act(async () => { await api(`/messages/${m.id}/done`, {}); drafts.delete(m.id) })),
      button('With files or secrets', () => { replyBelow(m, [...d.chosen, d.text].filter(Boolean).join('\n')); drafts.delete(m.id); text.value = ''; refresh(true) }),
      button('Answer', send, 'primary')))
}

const newsCard = m => el('article', { id: 'm' + m.id, className: 'card news' }, origin(m), ...about(m), ...content(m),
  div('actions', button('Reply', () => replyBelow(m)), button('Got it', () => act(() => api(`/messages/${m.id}/done`, {})), 'quiet')))

/// `open` has the oldest first.
function showHome(open, agents) {
  const mine = open.filter(m => m.via === 'human')
  const asked = open.filter(m => m.question)
  desk = { questions: [...asked.filter(m => m.question.urgent), ...asked.filter(m => !m.question.urgent)], news: open.filter(m => m.via !== 'human' && !m.question) }
  keepDrafts(asked)
  const { questions, news } = desk
  const root = agents.find(a => a.parent_id === null)
  return [
    questions.length > 0 && div('head', el('h2', {}, questions.length === 1 ? 'One question for you' : `${questions.length} questions for you`)),
    ...questions.map(questionCard),
    news.length > 0 && div('head apart', el('h2', {}, 'News'),
      news.length > 1 && button('Got it all', () => act(async () => { for (const m of desk.news) await api(`/messages/${m.id}/done`, {}) }))),
    ...news.map(newsCard),
    !questions.length && !news.length && div('empty', el('h1', {}, 'Nothing is waiting for you'),
      el('p', {}, 'Tell root what to do next, or ask about anything that happened before. Root is the agent at the top, and creates others for whatever you need.')),
    (mine.length > 0 || root?.running) && div('with-root',
      root?.running ? div('working', el('i'), el('i'), el('i'), el('span', {}, 'root is working')) : el('small', {}, root?.state === 'stopped' ? 'root is stopped' : 'root has not finished'),
      mine.length > 3 && link('#a' + root.id, `and ${mine.length - 3} more`),
      ...mine.slice(-3).map(m => link('#m' + m.id, `You: ${begin(m.body, 140) || 'attachments'}${m.about.length ? ` (about: ${begin(m.about[0].text)})` : ''}`))),
  ]
}

/// Root can take a question back, also while somebody is typing an answer.
function keepDrafts(asked) {
  for (const [id, d] of drafts) {
    if (answering.has(id) || asked.some(m => m.id === id)) continue
    drafts.delete(id)
    if (!d.text.trim()) continue
    $('body').value = [$('body').value, d.text].filter(Boolean).join('\n')
    grow()
    toast(`Question #${id} is closed. What you typed is in the box below.`, { seconds: 10 })
  }
}

/// One message on its own, with what it refers to.
async function showMessage(m, agents) {
  const names = new Map(agents.map(a => [a.id, a.name]))
  const before = await Promise.all(m.about.map(a => api('/messages/' + a.id)))
  return [
    div('head', el('h1', {}, 'Message #' + m.id), el('span', { className: 'dim' }, m.handled_at ? 'Nothing left to do.' : 'Not finished yet.'), button('Ask root about it', () => replyBelow(m), 'quiet')),
    ...[...before, m].map(x => message(x, names)),
  ]
}

/// What was said in a call with root.
async function showTranscript(id) {
  const { text } = await api('/calls/' + id)
  const names = { Human: 'you', Voice: 'voice', Agent: 'root to the voice', 'Agent, silently': 'root to the voice, silently', Note: '' }
  return [
    div('head', el('h1', {}, 'Your call with root')),
    div('card said', ...text.split('\n').map(l => l.match(/^\[([\d:]+)\] (Human|Voice|Agent, silently|Agent|Note): (.*)$/) || l && [l, '', '', l]).filter(Boolean).map(([, at, who, said]) =>
      el('p', { className: who.startsWith('Agent') || who === 'Note' ? 'dim' : '' }, el('b', { title: at }, names[who] || ''), ' ', said)),
    !text && el('p', { className: 'dim' }, 'Nobody said anything.')),
  ]
}

let sending = false
$('composer').onsubmit = e => {
  e.preventDefault()
  if (sending) return
  sending = true
  $('send').disabled = true
  act(async () => {
    if (uploads.some(u => !u.id)) toast('The message is sent when the files are uploaded', { seconds: 0 })
    await Promise.all(uploads.map(u => u.done))
    const body = $('body').value
    if (!body.trim() && !pictures.length && !uploads.length && !secrets.length) return
    await api('/messages', { body, refs: [...replyTo.keys()], images: pictures.map(p => p.slice(p.indexOf(',') + 1)), files: uploads.map(({ id, name, folder }) => ({ id, name, folder })), secrets })
    toast('')
    pictures = []
    uploads = []
    secrets = []
    showPictures()
    for (const id of replyTo.keys()) drafts.delete(id)
    $('body').value = ''
    grow()
    replyTo.clear()
    showRefs()
    if (location.hash) location.hash = ''
    followEnd = true
  }).finally(() => { sending = false; $('send').disabled = false })
}
function grow() {
  const [b, y, atEnd] = [$('body'), scrollY, isAtEnd()]
  b.style.height = 'auto'
  b.style.height = b.scrollHeight + 2 + 'px'
  scrollTo(0, atEnd ? document.body.scrollHeight : y) // measuring the height can move the page
}
$('body').oninput = grow
$('body').onkeydown = e => { if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) $('composer').requestSubmit() }

// Images to send, as data URLs.
let pictures = []
// Files and folders to send. They are uploaded at once, so that sending is quick.
let uploads = []
// Passwords and tokens to send. Only their values, because the agent names them.
let secrets = []
const maxUpload = 500 * 2 ** 20

function showPictures() {
  $('pictures').replaceChildren(...pictures.map((src, i) => div('picture', el('img', { src, alt: 'Image to send' }),
    el('button', { type: 'button', ariaLabel: 'Remove image', onclick: () => { pictures.splice(i, 1); showPictures() } }, '✕'))),
  ...uploads.map(u => el('span', { className: 'chip file' }, el('b', {}, u.name + (u.folder ? '/' : '')), el('span', {}, u.id ? size(u.size) : `${Math.floor(u.share * 100)} %`),
    button('✕', () => { uploads = uploads.filter(x => x !== u); u.request.abort(); showPictures() }))),
  ...secrets.map((_, i) => el('span', { className: 'chip file' }, el('b', {}, `Secret ${i + 1}`), button('✕', () => { secrets.splice(i, 1); showPictures() }))))
}

function addSecret() {
  if (secrets.length >= 10) return toast('A message can have up to 10 secrets', { bad: true })
  const value = el('textarea', { rows: 3, required: true, autofocus: true, autocomplete: 'off', spellcheck: false, ariaLabel: 'Secret', oninput: () => { short.hidden = !value.value.trim() || value.value.trim().length >= 8 } })
  const short = el('p', { className: 'warn', hidden: true }, 'With fewer than 8 characters, it cannot be hidden from the agent and the model provider.')
  openForm('Add secret', 'Attached to your message. The agent can use it but does not see it, and gives it a name itself.', [value, short], () => {
    if (!value.value.trim()) throw new Error('The secret is empty')
    secrets.push(value.value)
    showPictures()
    $('body').focus()
  }, 'Add')
}
$('secret').onclick = addSecret

function upload(name, blob, folder) {
  if (uploads.length >= 10) return toast('A message can have up to 10 files', { bad: true })
  if (blob.size > maxUpload) return toast(`${name} is larger than 500 MB`, { bad: true })
  const request = new XMLHttpRequest() // fetch does not tell the progress
  const u = { name, folder, size: blob.size, share: 0, request }
  uploads.push(u)
  u.done = new Promise((done, failed) => {
    request.upload.onprogress = e => { u.share = e.loaded / e.total; showPictures() }
    request.onload = () => {
      let reply = {}
      try { reply = JSON.parse(request.responseText) } catch { /* not from the hub */ }
      if (request.status !== 200) return failed(new Error(reply.error || `The hub answered ${request.status}`))
      u.id = reply.id
      showPictures()
      done()
    }
    request.onerror = () => failed(new Error('The connection was lost'))
    request.onabort = () => done()
  })
  u.done.catch(e => {
    uploads = uploads.filter(x => x !== u)
    showPictures()
    toast(`${name} was not uploaded: ${e.message}`, { bad: true, seconds: 10 })
  })
  request.open('POST', '/api/uploads')
  request.send(blob)
}

async function addFiles(files) {
  for (const file of files) {
    const image = /^image\/(png|jpeg|gif|webp)$/.test(file.type) && file.size <= 10 << 20
    if (!image || pictures.length >= 5) upload(file.name, file, false)
    else pictures.push(await new Promise((done, failed) => {
      const reader = new FileReader()
      reader.onload = () => done(reader.result)
      reader.onerror = () => failed(reader.error)
      reader.readAsDataURL(file)
    }))
  }
  showPictures()
  $('body').focus()
}

/// The files have paths that start with the name of the folder.
function addFolder(name, files) {
  if (files.length) upload(name, tar(files), true)
  else toast(`${name} has no files`, { bad: true })
  showPictures()
  $('body').focus()
}

/// One archive of all files. It only refers to them, so they are read while they are sent.
function tar(files) {
  const bytes = text => new TextEncoder().encode(text)
  const header = (path, length, type, modified) => {
    const h = new Uint8Array(512)
    const put = (at, text) => h.set(bytes(text), at)
    const number = (n, digits) => n.toString(8).padStart(digits, '0')
    h.set(bytes(path).slice(0, 100))
    put(100, '0000644\0' + '0000000\0' + '0000000\0' + number(length, 11) + '\0' + number(Math.floor(modified / 1000), 11) + '\0' + '        ' + type)
    put(257, 'ustar  \0')
    put(148, number(h.reduce((a, b) => a + b, 0), 6) + '\0 ')
    return h
  }
  const padding = length => new Uint8Array((512 - length % 512) % 512)
  const parts = []
  for (const { path, file } of files) {
    const long = bytes(path + '\0')
    if (long.length > 100) parts.push(header('././@LongLink', long.length, 'L', 0), long, padding(long.length))
    parts.push(header(path, file.size, '0', file.lastModified), file, padding(file.size))
  }
  return new Blob([...parts, new Uint8Array(1024)])
}

/// All files below a folder that was dropped.
async function walk(entry, path = entry.name) {
  if (entry.isFile) return [{ path, file: await new Promise((done, failed) => entry.file(done, failed)) }]
  const reader = entry.createReader()
  const out = []
  for (let some; (some = await new Promise((done, failed) => reader.readEntries(done, failed))).length;) { // not all at once
    for (const e of some) out.push(...await walk(e, `${path}/${e.name}`))
  }
  return out
}

const canAdd = () => !$('composer').hidden && !document.querySelector('dialog')
function showMenu(on) {
  $('attach-menu').hidden = !on
  $('attach').ariaExpanded = String(on)
}
$('attach').onclick = () => 'webkitdirectory' in HTMLInputElement.prototype ? showMenu($('attach-menu').hidden) : $('files').click()
document.addEventListener('click', e => { if (!e.target.closest('#attach')) showMenu(false) })
document.addEventListener('keydown', e => { if (e.key === 'Escape') showMenu(false) })
$('add-files').onclick = () => $('files').click()
$('add-folder').onclick = () => $('folder').click()
$('files').onchange = async e => { await addFiles([...e.target.files]); e.target.value = '' }
$('folder').onchange = e => {
  const files = [...e.target.files].map(file => ({ path: file.webkitRelativePath, file }))
  if (files.length) addFolder(files[0].path.split('/')[0], files)
  e.target.value = ''
}
document.addEventListener('paste', e => {
  const files = [...e.clipboardData.files]
  // Office programs add a picture of copied text, which is not what anybody wants to paste.
  if (!canAdd() || !files.length || e.clipboardData.types.includes('text/plain')) return
  e.preventDefault()
  addFiles(files)
})
document.addEventListener('dragover', e => { if (e.dataTransfer.types.includes('Files')) e.preventDefault() })
document.addEventListener('drop', async e => {
  if (!e.dataTransfer.types.includes('Files')) return
  e.preventDefault() // or the browser would open the file
  if (!canAdd()) return
  // Both are only there until the first await.
  const items = [...e.dataTransfer.items].filter(i => i.kind === 'file').map(i => [i.webkitGetAsEntry(), i.getAsFile()])
  try {
    await addFiles(items.filter(([entry]) => !entry?.isDirectory).map(([, file]) => file))
    for (const [entry] of items) if (entry?.isDirectory) addFolder(entry.name, await walk(entry))
  } catch (e) { toast(`This cannot be read: ${e.message}`, { bad: true }) }
})

// --- talking to root ---

// The sound goes directly to the voice service. The hub only connects the call.
let call

async function talk() {
  if (call) return
  if (!navigator.mediaDevices) throw new Error('The browser only allows the microphone on pages with HTTPS')
  const mine = call = { pc: new RTCPeerConnection(), sound: new Audio(), since: 0, caller: '', voice: '' }
  const over = () => call !== mine
  const { pc, sound } = mine
  toast('')
  try {
    mine.timer = setInterval(showCall, 1000)
    showCall()
    sound.autoplay = true
    pc.ontrack = e => { sound.srcObject = new MediaStream([e.track]); sound.play().catch(() => toast('The browser does not play the sound', { bad: true })) }
    pc.onconnectionstatechange = () => {
      if (pc.connectionState === 'connected') { mine.since ||= Date.now(); showCall() }
      if (pc.connectionState === 'failed') hangUp(mine, 'The connection was lost')
    }
    pc.createDataChannel('oai-events').onmessage = e => callEvent(mine, JSON.parse(e.data))
    const mic = await navigator.mediaDevices.getUserMedia({ audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true } })
    if (over()) return mic.getTracks().forEach(t => t.stop())
    mine.mic = mic
    for (const track of mic.getAudioTracks()) pc.addTrack(track, mic)
    // It has to be in the offer, but sends nothing until a screen is shared.
    const video = pc.addTransceiver('video', { direction: 'sendonly' })
    await pc.setLocalDescription()
    // All candidates must be in the offer, but one that takes long is not worth waiting for.
    await new Promise(done => {
      const check = () => { if (pc.iceGatheringState === 'complete') done() }
      pc.onicegatheringstatechange = check
      setTimeout(done, 3000)
      check()
    })
    if (over()) return
    const { id, sdp } = await api('/calls', { sdp: pc.localDescription.sdp })
    mine.id = id
    if (over()) return api(`/calls/${id}/end`, {})
    await pc.setRemoteDescription({ type: 'answer', sdp })
    // Phones cannot share their screen, and older voice models take no video.
    if (video.currentDirection === 'sendonly' && navigator.mediaDevices.getDisplayMedia) mine.video = video.sender
    // A phone that locks its screen would cut off the microphone.
    mine.lock = await navigator.wakeLock?.request('screen').catch(() => null)
    if (over()) mine.lock?.release()
  } catch (e) {
    if (over()) return
    hangUp(mine)
    throw e.name === 'NotAllowedError' ? new Error('The browser does not allow the microphone') : e.name === 'NotFoundError' ? new Error('No microphone was found') : e
  }
}

/// Without an id, the call was never connected.
function hangUp(c, reason) {
  if (!c || call !== c) return
  call = undefined
  clearInterval(c.timer)
  c.mic?.getTracks().forEach(t => t.stop())
  c.screen?.stop()
  c.pc.close()
  c.sound.srcObject = null
  c.lock?.release()
  if (c.id) api(`/calls/${c.id}/end`, {}).catch(() => {}) // it notices by itself as well
  if (reason) toast(reason)
  showCall()
}

async function shareScreen(c) {
  // The voice only looks at some pictures, so a smooth video would be a waste.
  const stream = await navigator.mediaDevices.getDisplayMedia({ video: { frameRate: { max: 5 } }, audio: false })
  const [track] = stream.getVideoTracks()
  if (call !== c) return track.stop()
  track.contentHint = 'text' // sharp rather than smooth
  track.onended = () => stopSharing(c).catch(e => toast(e.message, { bad: true })) // with the browser's own button
  c.screen = track
  try {
    await api(`/calls/${c.id}/video`, { on: true }) // first, because it costs money from now on
    if (c.screen === track && call === c) await c.video.replaceTrack(track)
  } catch (e) {
    if (call === c) await stopSharing(c).catch(() => {})
    throw e
  }
}

async function stopSharing(c) {
  if (!c.screen) return
  c.screen.onended = null
  c.screen.stop()
  c.screen = undefined
  if (call !== c) return
  showCall()
  await c.video.replaceTrack(null)
  await api(`/calls/${c.id}/video`, { on: false })
}

function callEvent(c, e) {
  const who = { 'session.input_transcript.delta': 'caller', 'session.output_transcript.delta': 'voice' }[e.type]
  if (who) {
    // What somebody says after a pause replaces what they said before.
    c[who] = (e.start_ms - c[who + 'End'] < 2000 ? c[who] : '') + e.delta
    c[who + 'End'] = e.end_ms
    c.last = who
  } else if (e.type === 'session.closed') return hangUp(c, 'The call is over')
  showCall()
}

function showCall() {
  $('call').hidden = !call
  $('talk').disabled = !!call
  document.body.classList.toggle('calling', !!call)
  if (!call) return
  const s = Math.floor((Date.now() - call.since) / 1000)
  const muted = call.mic?.getAudioTracks().some(t => !t.enabled) || false
  $('call-state').textContent = call.since ? `Talking to root · ${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}${muted ? ' · muted' : ''}${call.screen ? ' · sharing your screen' : ''}` : 'Calling root …'
  // The end of it, because that is what was just said.
  $('call-text').textContent = call.last ? (call.last === 'caller' ? 'You: ' : '') + call[call.last].trim().replace(/^.*(?=.{90}$)/s, '… ') : ''
  $('mute').textContent = muted ? 'Unmute' : 'Mute'
  $('mute').ariaPressed = String(muted)
  $('share').hidden = !call.since || !call.video
  $('share').textContent = call.screen ? 'Stop sharing' : 'Share screen'
}
$('talk').onclick = () => talk().catch(e => { if (e.message !== 'Log in first') toast(e.message, { bad: true, seconds: 10 }) })
$('hang-up').onclick = () => hangUp(call)
$('share').onclick = async () => {
  const c = call
  if (!c) return
  $('share').disabled = true
  try {
    await (c.screen ? stopSharing(c) : shareScreen(c))
  } catch (e) {
    // Choosing nothing is not an error.
    if (e.name !== 'NotAllowedError' && call === c) toast(e.message, { bad: true })
  } finally {
    $('share').disabled = false
    showCall()
  }
}
$('mute').onclick = () => { call?.mic?.getAudioTracks().forEach(t => { t.enabled = !t.enabled }); showCall() }

// --- agents ---

const state = a => a.state === 'active' ? a.running ? 'running' : 'idle' : a.state
const badge = a => el('span', { className: 'state ' + state(a) }, state(a))
const cell = (...c) => el('td', {}, ...c)
const table = (head, rows) => div('scroll', el('table', {}, el('tr', {}, ...head.map(h => el('th', {}, h))), ...rows))
const section = (title, action, ...content) => el('section', { className: 'card' }, div('title', el('h2', {}, title), action), ...content)

async function showAgents(agents) {
  const tree = parent => {
    const children = agents.filter(a => a.parent_id === parent)
    return children.length > 0 && el('ul', { className: parent === null ? 'tree' : '' }, ...children.map(a => el('li', {},
      el('a', { className: 'agent', href: '#a' + a.id },
        el('span', { className: 'dot ' + state(a), title: state(a) }),
        el('span', { className: 'who' }, el('b', {}, a.name), el('small', {}, [state(a), a.model].filter(Boolean).join(' · '))),
        a.open > 0 && el('span', { className: 'chip', title: 'Messages it has not finished' }, String(a.open), el('span', {}, 'open')),
        el('span', { className: 'use' }, el('small', {}, usd(a.spent), el('span', {}, ` of ${usd(a.budget)}`)), meter(a.spent, a.budget))),
      tree(a.id))))
  }
  const running = agents.filter(a => a.running).length
  return [
    div('head', el('h1', {}, 'Agents'), el('span', { className: 'dim' }, `${agents.length} in total, ${running} running. Costs are for today (UTC).`)),
    el('section', { className: 'card' }, tree(null)),
  ]
}

const changeLimit = (a, name, title, hint, old) => {
  const value = input({ type: 'number', step: 'any', min: 0, required: true, value: old, autofocus: true })
  openForm(title, hint, [field(name === 'budget' ? 'USD per day' : 'GB', value)], () => api(`/agents/${a.id}/limits`, { [name]: +value.value }))
}

// A form in a dialog, because the page behind it is redrawn all the time. `save` can fail.
function openForm(title, hint, fields, save, done = 'Save') {
  const error = el('p', { className: 'warn' })
  const dialog = el('dialog', {}, el('form', { onsubmit: async e => {
    e.preventDefault()
    try {
      await save()
      dialog.close()
      await show(true)
    } catch (e) { error.textContent = e.message }
  } },
    el('h1', {}, title), hint && el('p', { className: 'dim' }, hint), ...fields, error,
    el('div', { className: 'row' }, button('Cancel', () => dialog.close(), 'quiet'), el('button', { className: 'primary' }, done))))
  dialog.onclose = () => dialog.remove()
  document.body.append(dialog)
  dialog.showModal()
}
// No spell checker, because some browsers send the text to a server for that.
const input = props => el('input', { autocomplete: 'off', spellcheck: false, ...props })
const field = (label, e) => el('label', {}, label, e)
function select(options, value) {
  const e = el('select', {}, ...options.map(([value, text]) => el('option', { value }, text)))
  e.value = value
  return e
}

// --- models ---

/// Stands in place of a URL, see claude.rs.
const CLAUDE_CODE = 'claude-code'

function editProvider(p) {
  const name = input({ value: p?.name || '', required: true, placeholder: 'Anthropic' })
  const url = input({ value: p?.url || '', placeholder: 'https://api.anthropic.com' })
  const key = input({ type: 'password', autocomplete: 'new-password', required: !p, placeholder: p ? 'unchanged' : '' })
  const kind = select([['', 'API with a key'], [CLAUDE_CODE, 'Claude Code with your subscription']], p?.url === CLAUDE_CODE ? CLAUDE_CODE : '')
  const address = field('URL, without /v1/messages. Empty for Anthropic itself', url)
  const keyName = el('span')
  const note = el('p', { className: 'dim' }, 'Run "claude setup-token" on your computer and copy the token from there. It is valid for a year.')
  kind.onchange = () => {
    const code = kind.value === CLAUDE_CODE
    address.hidden = code
    note.hidden = !code
    keyName.textContent = code ? 'Token' : 'API key'
    if (url.value === CLAUDE_CODE) url.value = ''
    name.placeholder = code ? 'Claude Code' : 'Anthropic'
  }
  kind.onchange()
  // An existing provider keeps its kind, because the key would not fit.
  openForm(p ? 'Change ' + p.name : 'New provider', 'Anthropic, any endpoint that is compatible with its API, or Claude Code.',
    [!p && field('Kind', kind), field('Name', name), address, el('label', {}, keyName, key), note],
    () => api('/providers', { id: p?.id || 0, name: name.value.trim(), url: kind.value || url.value.trim(), key: key.value, enabled: p?.enabled ?? true }))
}

function editModel(provider, m, known) {
  const number = value => input({ type: 'number', step: 'any', min: 0, required: true, value: value ?? '' })
  const apiName = input({ value: m?.api_name || '', required: true, autofocus: true })
  // Suggestions from the provider. Any other name can be typed as well.
  const offered = el('datalist', { id: 'offered' })
  const note = el('span', { className: 'dim' }, 'Loading the list of models …')
  apiName.setAttribute('list', 'offered')
  api(`/providers/${provider.id}/models`).then(names => {
    offered.append(...names.map(value => el('option', { value })))
    note.textContent = `${names.length} models available. Type to search.`
  }).catch(e => { note.textContent = `Type the name, the provider does not list its models (${e.message})` })
  const name = input({ value: m?.name || '', placeholder: 'the same' })
  const description = input({ value: m?.description || '', placeholder: 'cheap, for simple routine work' })
  const price = { input: number(m?.input), cache_read: number(m?.cache_read), cache_write: number(m?.cache_write), output: number(m?.output) }
  const effort = select([['', `don't send (also no thinking)`], ...['low', 'medium', 'high', 'xhigh', 'max'].map(x => [x, x])], m?.effort ?? 'medium')
  const limit = number(m?.context_limit ?? 150000)
  apiName.oninput = () => {
    const k = known.find(k => k.name === apiName.value.trim())
    if (!k) return
    for (const x in price) price[x].value = +k.price[x].toFixed(4)
    limit.value = k.context_limit
  }
  openForm(m ? 'Change ' + m.name : 'New model of ' + provider.name, 'Budgets are calculated from these prices, in USD per million tokens.'
    + (provider.url === CLAUDE_CODE ? ' With a subscription you do not pay them, but they keep budgets working as a limit.' : ''), [
    el('label', {}, 'Name at the provider', apiName, offered, note), field('Name for agents', name), field('What agents should use it for', description),
    div('pair', field('Input', price.input), field('Output', price.output), field('Cache read', price.cache_read), field('Cache write', price.cache_write)),
    field('Effort', effort), field('Start with a fresh context after this many tokens', limit),
  ], () => api('/models', {
    id: m?.id || 0, provider_id: provider.id, api_name: apiName.value.trim(), name: name.value.trim() || apiName.value.trim(),
    description: description.value.trim(), ...Object.fromEntries(Object.entries(price).map(([k, e]) => [k, +e.value])),
    effort: effort.value, context_limit: Math.round(+limit.value), enabled: m?.enabled ?? true,
  }))
}

function editVoice(voices, v) {
  const key = input({ type: 'password', autocomplete: 'new-password', required: !v, autofocus: true, placeholder: v ? 'unchanged' : '' })
  const offered = el('datalist', { id: 'voices' }, ...voices.flatMap(([language, names]) => names.split(' ').map(value => el('option', { value }, language))))
  const voice = input({ value: v?.voice || 'marin', required: true })
  voice.setAttribute('list', 'voices')
  const model = input({ value: v?.model || 'gpt-live-1.2', required: true })
  const price = input({ type: 'number', step: 'any', min: 0, required: true, value: v?.price ?? 0.05 })
  const video = input({ type: 'number', step: 'any', min: 0, required: true, value: v?.video_price ?? 0.02 })
  const url = input({ value: v?.url || '', placeholder: 'https://api.openai.com' })
  openForm('Voice', 'Calls use GPT-Live by OpenAI, which gets the sound, your screen while you share it, and the chat with root when you call. Agents keep their own models.', [
    field('OpenAI API key', key), el('label', {}, 'Voice', voice, offered, el('span', { className: 'dim' }, 'For example nuri, juni or flitz for German. All of them speak every language. Agents can choose others for their voice lines.')),
    div('pair', field('Model', model), field('URL. Empty for OpenAI itself', url)),
    div('pair', field('USD per minute', price), field('More with video, USD per minute', video)),
  ], () => api('/voice', { key: key.value, voice: voice.value.trim(), model: model.value.trim(), price: +price.value, video_price: +video.value, url: url.value.trim() }))
}

async function showModels() {
  const { providers, models, usage, known, voice, voices, voice_cost, token_seconds } = await api('/models')
  const change = (path, body) => () => act(() => api(path, body || {}))
  const remove = (path, name) => () => { if (confirm(`Delete ${name}?`)) act(() => api(path, {})) }
  // A year after it was entered, because the token does not tell.
  const expiry = p => {
    const end = (p.key_at + token_seconds) * 1000, days = Math.floor((end - Date.now()) / 86400000)
    return el('span', { className: days < 14 ? 'warn' : '', title: 'Estimated: one year after the token was entered here' },
      days < 0 ? 'the token has probably expired' : `token valid until about ${new Date(end).toLocaleDateString()}`)
  }
  const row = (p, m) => {
    const u = usage[m.id]
    return div('model' + (m.enabled && p.enabled ? '' : ' dim'),
      div('name', el('b', {}, m.name), m.is_default && el('span', { className: 'chip' }, 'default'), !m.enabled && el('span', { className: 'chip off' }, 'disabled')),
      m.description && div('dim', m.description),
      div('meta', el('span', {}, `$${m.input} in, $${m.output} out`), el('span', {}, m.effort ? `${m.effort} effort` : 'no effort setting'),
        u && el('span', {}, `${usd(u.cost)} in 7 days`),
        u && el('span', { className: u.cached < .3 && u.calls > 20 ? 'warn' : '' }, `${Math.round(u.cached * 100)}% of input cached`)),
      div('meta',
        button('Change', () => editModel(p, m, known)),
        button('Test', async () => {
          toast(`Testing ${m.name} …`, { seconds: 0 })
          try { toast(`${m.name}: ${(await api(`/models/${m.id}/test`, {})).result}`) } catch (e) { toast(`${m.name}: ${e.message}`, { bad: true, seconds: 20 }) }
        }),
        !m.is_default && button('Make default', change(`/models/${m.id}/default`)),
        !m.is_default && button(m.enabled ? 'Disable' : 'Enable', change('/models', { ...m, enabled: !m.enabled })),
        !m.is_default && button('Delete', remove(`/models/${m.id}/delete`, m.name))))
  }
  return [
    div('head', el('h1', {}, 'Models'), el('span', { className: 'dim' }, 'Prices in USD per million tokens.'), button('Add provider', () => editProvider(), 'quiet')),
    !models.length && div('empty', el('h1', {}, 'Agents need a model'), el('p', {}, 'Add a provider, and then a model. The first model becomes the default.')),
    ...providers.map(p => el('section', { className: 'card' + (p.enabled ? '' : ' disabled') },
      div('title', el('h2', {}, p.name, ' ', !p.enabled && el('span', { className: 'chip off' }, 'disabled')), el('button', { className: 'quiet', onclick: () => editModel(p, null, known) }, 'Add model')),
      div('meta', el('span', {}, p.url === CLAUDE_CODE ? 'Claude Code with your subscription' : p.url || 'api.anthropic.com'),
        p.url === CLAUDE_CODE && expiry(p), button('Change', () => editProvider(p)),
        button(p.enabled ? 'Disable' : 'Enable', change('/providers', { ...p, enabled: !p.enabled })),
        button('Delete', remove(`/providers/${p.id}/delete`, `${p.name} and its models`))),
      ...models.filter(m => m.provider_id === p.id).map(m => row(p, m)))),
    section('Voice', !voice && el('button', { className: 'quiet', onclick: () => editVoice(voices) }, 'Set up'),
      voice ? div('meta', el('span', {}, `${voice.model}, voice ${voice.voice}`), el('span', {}, `$${voice.price} per minute, $${+(voice.price + voice.video_price).toFixed(4)} with video`), voice_cost > 0 && el('span', {}, `${usd(voice_cost)} in 7 days`),
        button('Change', () => editVoice(voices, voice)), button('Delete', remove('/voice/delete', 'the voice settings')))
        : el('p', { className: 'dim' }, 'With an OpenAI API key, you can talk to root, and agents can create voice lines for calls with others.')),
  ]
}

async function changeModel(a) {
  const { models } = await api('/models')
  const model = select([['', `default (${models.find(m => m.is_default)?.name || 'none'})`], ...models.map(m => [m.id, m.name + (m.enabled ? '' : ' (disabled)')])], a.model_id ?? '')
  openForm('Model of ' + a.name, 'Used from the next run on. A disabled model is replaced by the default one.', [field('Model', model)],
    () => api(`/agents/${a.id}/model`, { model_id: model.value ? +model.value : null }))
}

/// The path of an agent, with links to those above it.
function crumbs(path, id, agents) {
  const ids = []
  for (let a = agents.find(a => a.id === id); a; a = agents.find(b => b.id === a.parent_id)) ids.unshift(a.id)
  return path.split('/').flatMap((name, i) => [i > 0 && el('span', { className: 'dim' }, ' / '), ids[i] && ids[i] !== id ? link('#a' + ids[i], name) : name])
}

async function showAgent(id, agents) {
  const d = await api('/agents/' + id)
  const a = agents.find(a => a.id === id) || d.agent
  const alive = a.state !== 'destroyed'
  const names = new Map(agents.map(a => [a.id, a.name]))
  names.set(id, d.agent.name)
  const memory = d.notes.find(n => n.path === 'MEMORY.md')
  const notes = d.notes.filter(n => n !== memory)
  const tile = (title, value, change, ...more) => div('tile', el('small', {}, title), el('b', {}, value), ...more, button('Change', change))
  return [
    div('head', el('h1', {}, ...crumbs(d.path, id, agents)), badge(a),
      alive && (a.state === 'stopped'
        ? button('Start', () => act(() => api(`/agents/${id}/start`, {})), 'primary')
        : button('Stop', () => act(() => api(`/agents/${id}/stop`, {})), 'quiet'))),
    alive && div('tiles',
      tile('Model', d.model || 'none', () => act(() => changeModel(a))),
      tile('Spent today', `${usd(a.spent)} of ${usd(a.budget)}`, () => changeLimit(a, 'budget', 'Budget of ' + a.name, 'Includes all agents below it.', a.budget), meter(a.spent, a.budget)),
      tile('Disk', `${a.disk.toFixed(1)} of ${a.disk_limit} GB`, () => changeLimit(a, 'disk', 'Disk limit of ' + a.name, 'Above it, the agent and its container are stopped.', a.disk_limit), meter(a.disk, a.disk_limit)),
      tile('RAM limit', `${a.memory} GB`, () => changeLimit(a, 'memory', 'RAM limit of ' + a.name, 'Applies right away. If the agent is using more than that, some of its programs are killed.', a.memory))),
    section('Brief', null, markdown(d.agent.brief)),
    alive && section('Memory', memory && link(fileLink(id, 'MEMORY.md'), 'Open'),
      d.memory?.trim() ? div('excerpt', markdown(d.memory.slice(0, 5000))) : el('p', { className: 'dim' }, 'It has not written down anything yet.'),
      memory?.size > d.memory_shown && el('p', { className: 'warn' }, `MEMORY.md has ${size(memory.size)}, but the agent only sees the first ${size(d.memory_shown)}.`),
      notes.length > 0 && table(['Note', 'Size', 'Changed'], notes.map(n => el('tr', {}, cell(link(fileLink(id, n.path), n.path.slice(6))), cell(size(n.size)), cell(time(n.changed_at)))))),
    alive && d.secrets.length > 0 && section('Secrets', null, div('chips', ...d.secrets.map(s => el('span', { className: 'chip' }, s)))),
    d.tasks.length > 0 && section('Running commands', null, table(['Task', 'Since', 'Command'], d.tasks.map(t => el('tr', {}, cell(t.id), cell(clock(t.started_at)), cell(el('code', {}, t.command.slice(0, 200))))))),
    d.inboxes.length > 0 && section('Inboxes', null, table(['Name', 'For'], d.inboxes.map(i => el('tr', {}, cell(el('b', {}, i.name)), cell(i.description))))),
    d.voice_lines.length > 0 && section('Voice lines', null, table(['Name', 'Callers', 'Voice', 'Updates'], d.voice_lines.map(l => el('tr', {}, cell(el('b', {}, l.name)), cell(l.callers), cell(l.voice || 'default'), cell(l.update_minutes ? `every ${l.update_minutes} min` : 'when needed'))))),
    d.voice_calls.length > 0 && section('Calls', null, table(['Started', 'With', 'Minutes', 'Cost', ''], d.voice_calls.map(c => el('tr', {}, cell(time(c.started_at)), cell(c.line || 'you'),
      cell((c.seconds / 60).toFixed(1)), cell(usd(c.cost)), cell(!c.ended_at ? button('Hang up', () => act(() => api(`/calls/${c.id}/end`, {}))) : !c.line && link('#c' + c.id, 'What was said')))))),
    section('Runs', null, d.runs.length ? table(['Started', 'Outcome', 'Calls', 'Cost'], d.runs.map(r => el('tr', {},
      cell(link('#r' + r.id, time(r.started_at))), el('td', { className: r.outcome?.startsWith('failed') ? 'warn' : '' }, r.outcome || el('span', { className: 'state running' }, 'running'), r.dream && ' ', r.dream && el('span', { className: 'chip', title: 'The agent put its memory in order' }, 'dream')),
      cell(r.calls), cell(usd(r.cost))))) : el('p', { className: 'dim' }, 'It has not run yet.')),
    el('h2', { className: 'apart' }, 'Messages, newest first'), ...d.messages.map(m => message(m, names)),
  ]
}

const fileLink = (id, path) => `#f${id}/${encodeURIComponent(path)}`
let plain = false // show files as they are instead of formatted

async function showFile(id, file, agents) {
  const { path, text } = await api(`/agents/${id}/file?path=${encodeURIComponent(file)}`)
  return [
    div('head', el('h1', {}, ...crumbs(path, 0, agents), el('span', { className: 'dim' }, ' / '), file),
      button(plain ? 'Show formatted' : 'Show plain text', () => { plain = !plain; refresh(true) }, 'quiet')),
    link('#a' + id, 'Show agent'),
    plain ? el('pre', { className: 'whole' }, text) : el('section', { className: 'card' }, markdown(text)),
  ]
}

let opened = {} // the last document, which never changes: { id, text }

/// A Markdown file from a message.
async function showDocument(id, file) {
  const m = await api('/messages/' + id)
  const f = m.files.find(f => f.id === file)
  if (!f?.kept || !isDocument(f)) throw new Error('There is no such document')
  const from = download(f)
  if (opened.id !== f.id) {
    const r = await fetch(from.href)
    if (!r.ok) throw new Error(r.status === 404 ? 'The file is gone' : `The hub answered ${r.status}`)
    opened = { id: f.id, text: await r.text() }
  }
  return [
    div('head', el('h1', {}, f.name), link('#m' + id, 'Show message'),
      button('Ask root about it', () => replyBelow(m), 'quiet'),
      button(plain ? 'Show formatted' : 'Show plain text', () => { plain = !plain; refresh(true) }, 'quiet'),
      el('a', from, 'Download')),
    plain ? el('pre', { className: 'whole' }, opened.text) : el('section', { className: 'card document' }, markdown(opened.text, { wrapped: true })),
  ]
}

async function showRun(id, agents) {
  const { log, agent, path } = await api('/runs/' + id)
  const out = [div('head', el('h1', {}, ...crumbs(path, 0, agents), el('span', { className: 'dim' }, ' / '), `run ${id}`), link('#a' + agent, 'Show agent'))]
  if (!log) return [...out, el('p', { className: 'dim' }, 'This run has no log.')]
  // Titles look like "=== 12:34:56 bash ===". Times are UTC.
  const parts = log.split(/^=== (\d\d:\d\d:\d\d) (.*) ===$/m)
  for (let i = 1; i < parts.length; i += 3) {
    const [at, title, body] = [parts[i], parts[i + 1], parts[i + 2].trim()]
    const kind = ['hub', 'agent', 'thinking', 'result', 'error'].includes(title) ? title : 'call'
    out.push(div('step ' + kind, div('meta', el('b', {}, title), el('span', {}, at)),
      kind === 'agent' || kind === 'thinking' ? markdown(body) : el('pre', {}, body)))
  }
  return out
}

// --- navigation and refresh ---

let shown = ''       // the current view's data, to redraw only on changes
let followEnd = false // show what comes after the message that was just sent
let wasHome = false   // whether the home page is on the screen
let turn = 0
let offline = false
let ready = false    // whether we know that there is a model

const isAtEnd = () => innerHeight + scrollY >= document.body.scrollHeight - 40

/// Call the result after a change, to keep the messages on the screen where they are. Not every browser does that.
function keepPlace() {
  const top = e => e.getBoundingClientRect().top
  const visible = [...main.querySelectorAll(':scope > article')].filter(e => e.getBoundingClientRect().bottom > 120 && top(e) < innerHeight).map(e => [e.id, top(e)])
  return () => {
    const [id, before] = visible.find(([id]) => $(id)) || []
    if (id) scrollBy(0, top($(id)) - before)
  }
}

/// Parts that did not change stay, also between others that did. None is moved, because that would end typing in it.
function update(next) {
  let at = main.firstElementChild
  for (const e of next) {
    let same = at
    while (same && !same.isEqualNode(e)) same = same.nextElementSibling
    if (!same) { main.insertBefore(e, at); continue }
    while (at !== same) { const gone = at; at = at.nextElementSibling; gone.remove() }
    at = same.nextElementSibling
  }
  while (at) { const gone = at; at = at.nextElementSibling; gone.remove() }
}

async function show(force) {
  const mine = ++turn
  if (!ready) {
    ready = true
    try { if (!(await api('/models')).models.length) location.hash = '#models' } catch { ready = false }
  }
  const [, kind, id, file] = location.hash.match(/^#([a-z]*)(\d*)(?:\/(.+))?$/) || [, '', '']
  const [agents, open] = await Promise.all([api('/agents'), api('/messages?open=true')])
  open.reverse()
  // Notifications lead to a message, which is a card on the home page as long as it waits for the human.
  const isCard = kind === 'm' && open.some(m => m.id === +id && m.via !== 'human')
  const isHome = isCard || !['m', 'c', 'a', 'f', 'd', 'r', 'agents', 'models'].includes(kind)
  const view = isHome ? showHome(open, agents) : kind === 'models' ? await showModels() : kind === 'agents' ? await showAgents(agents) : kind === 'a' ? await showAgent(+id, agents)
    : kind === 'm' ? await showMessage(await api('/messages/' + id), agents) : kind === 'c' ? await showTranscript(id) : kind === 'f' ? await showFile(+id, decodeURIComponent(file), agents) : kind === 'd' ? await showDocument(id, file) : await showRun(+id, agents)
  if (mine !== turn) return // the user has moved on
  if (offline) { offline = false; toast('Connected again') }
  const [atEnd, restore] = [isAtEnd(), keepPlace()]
  $('composer').hidden = !isHome && kind !== 'm' && kind !== 'd'
  document.querySelectorAll('nav a').forEach(a => a.classList.toggle('here', a.hash === (isHome || kind === 'm' || kind === 'd' ? '' : kind === 'models' ? '#models' : '#agents')))
  const waiting = open.filter(m => m.question).length
  $('count').hidden = !waiting
  $('count').textContent = waiting
  document.title = waiting ? `(${waiting}) agent-hub` : 'agent-hub'
  const root = agents.find(a => a.parent_id === null)
  $('today').hidden = !root
  if (root) $('today').replaceChildren(el('span', {}, el('b', {}, usd(root.spent)), ' today'), meter(root.spent, root.budget))
  const next = el('main', {}, ...view.filter(Boolean))
  if (!force && next.innerHTML === shown) return restore()
  shown = next.innerHTML
  const known = new Set([...main.querySelectorAll(':scope > article')].map(e => e.id))
  const arrived = isHome && !wasHome
  wasHome = isHome
  // Parts that did not change stay, which keeps selected text and scroll positions. Not on pages
  // whose buttons hold data that may have changed.
  if (isHome || kind === 'r') update([...next.children])
  else main.replaceChildren(...next.children)
  if (isCard) $('m' + id)?.classList.add('target')
  if (isCard && force === 'moved') $('m' + id).scrollIntoView({ block: 'center' })
  else if (force === 'moved' || arrived && !followEnd) scrollTo(0, 0)
  else if (isHome && (followEnd || atEnd) && !main.contains(document.activeElement)) {
    // What just arrived is read from its beginning.
    const first = [...main.querySelectorAll(':scope > .news')].find(e => !known.has(e.id))
    if (first) first.scrollIntoView({ block: 'start' })
    else if (followEnd) scrollTo(0, document.body.scrollHeight)
    else restore()
  } else restore()
  followEnd = false
}

const refresh = how => show(how).catch(e => {
  if (e instanceof TypeError) { offline = true; e = new Error('The hub cannot be reached') }
  if (e.message !== 'Log in first') toast(e.message, { bad: true, seconds: 0 })
})
onhashchange = () => refresh(followEnd ? true : 'moved')
setInterval(() => { if (!document.hidden) refresh() }, 3000)
refresh('moved')
