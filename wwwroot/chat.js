// A chat pane: one Claude session spoken to in stream-json through its host, rendered as a
// conversation instead of a terminal. ChatModel turns the host's lines into items and knows nothing
// of the page; ChatPane draws them and owns the socket.
(function (root) {
  'use strict';

  const INTERRUPTED = '[Request interrupted by user';
  // The host revision (ChatStream.Revision) from which a viewer that attaches is given what is being said, and a turn
  // keeps what it left half said. Before it, a viewer that was watching can show more than one that was not.
  const HOST_REPLAYS = 7;
  const HOST_DOCUMENTS = 8;
  const SOLO_TOOLS = new Set(['AskUserQuestion', 'ExitPlanMode', 'Agent', 'Task', 'Advisor']);
  // Tools the service runs for the model, by the name the pane shows: the advisor is a second model asked for a
  // review, and reads as a step of its own. Any other keeps the name it came with.
  const SERVER_TOOLS = { advisor: 'Advisor' };
  // Calls that are meant to be still running when the turn that made them ends.
  const OUTLIVES_TURN = new Set(['Schedule']);

  // What a tool the service ran came back with. It arrives in the model's own message, not as a reply to it. The
  // advisor's advice is the model's to read: the pane is mostly handed a sealed copy, and says that it was given.
  function serverResult(block) {
    const c = block.content;
    if (c && typeof c === 'object' && !Array.isArray(c)) {
      const kind = String(c.type || '');
      if (kind.endsWith('_error')) return { text: (block.type === 'advisor_tool_result' ? 'Advisor unavailable' : 'Failed') + (c.error_code ? ' (' + c.error_code + ')' : ''), error: true };
      if (typeof c.text === 'string') return { text: c.text, error: false };
      if (kind === 'advisor_redacted_result') return { text: 'Reviewed the conversation. Its advice went to the model and is not shown here.', error: false };
    }
    return { text: resultText(c), error: false };
  }
  const SET_PREFIX = 'sd-set-';
  // How long a conversation has to have been quiet for the time to be said where it picks up again.
  const PAUSE_MS = 60 * 60000;
  // How long a conversation has to have been quiet for the age of its last message to be said under it. Short: it
  // is the one time someone looking at a chat can always see, and "a minute ago" already says the chat is done.
  const QUIET_MS = 60000;

  // When a line was said, in ms, or null when it does not say (an agent whose replay carries no times).
  function stampOf(line) {
    const t = typeof line.timestamp === 'string' ? Date.parse(line.timestamp) : typeof line.timestamp === 'number' ? line.timestamp : NaN;
    return Number.isFinite(t) ? t : null;
  }

  function sameDay(a, b) {
    const x = new Date(a), y = new Date(b);
    return x.getFullYear() === y.getFullYear() && x.getMonth() === y.getMonth() && x.getDate() === y.getDate();
  }

  // Whether the time is worth saying before something said at `at`, when the last thing before it was said at
  // `prev`: at the start, after an hour's quiet, and when the day has changed.
  function pauseBefore(prev, at) {
    return prev === null || at - prev >= PAUSE_MS || !sameDay(prev, at);
  }

  // A time as someone reads it now: the clock alone names today, then yesterday, a weekday within the week, a date
  // within the year, and the year after that. `inSentence` is the same after other words: today goes unsaid.
  // It is worked out from `now` every time it is shown, since a pane stays open for days.
  // The formats are made once: the times on show are worded again each time a pane is come back to.
  const DATED = { weekday: 'long', month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' };
  const FORMATS = {};
  const format = (name, options) => FORMATS[name] || (FORMATS[name] = new Intl.DateTimeFormat(undefined, options));

  function timeLabel(at, now, inSentence) {
    const when = new Date(at);
    const clock = format('clock', { hour: 'numeric', minute: '2-digit' }).format(when);
    const midnight = t => { const d = new Date(t); return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime(); };
    const days = Math.round((midnight(now) - midnight(at)) / 86400000);
    if (days <= 0) return inSentence ? clock : 'Today ' + clock;
    if (days === 1) return (inSentence ? 'yesterday ' : 'Yesterday ') + clock;
    if (days < 7) return format('weekday', { weekday: 'long' }).format(when) + ' ' + clock;
    if (when.getFullYear() !== new Date(now).getFullYear()) return format('year', Object.assign({ year: 'numeric' }, DATED)).format(when);
    return format('date', DATED).format(when);
  }

  // How long since, in whole words, for the line that says when a conversation was last heard from.
  function since(at, now) {
    const count = (n, unit) => `${n} ${unit}${n === 1 ? '' : 's'} ago`;
    const minutes = Math.max(0, Math.floor((now - at) / 60000));
    if (minutes < 60) return count(Math.max(1, minutes), 'minute');
    if (minutes < 24 * 60) return count(Math.floor(minutes / 60), 'hour');
    const days = Math.floor(minutes / (24 * 60));
    if (days < 60) return count(days, 'day');
    if (days < 730) return count(Math.floor(days / 30), 'month');
    return count(Math.floor(days / 365), 'year');
  }

  function fullTime(at) {
    return format('full', { dateStyle: 'full', timeStyle: 'short' }).format(new Date(at));
  }
  const DRAFT_PREFIX = 'sd.chat.draft:';
  // How wide the conversation column is. The person sets it by dragging the column's edge; it is one width for every
  // chat on the page and is kept, like a window's size.
  const WIDE_KEY = 'sd.chat.wide', WIDE_MIN = 480, GRIP_INSET = 6;
  const widePanes = new Set();
  // Every open pane's way of wording its times again, on one slow timer for them all.
  const clocks = new Set();
  if (typeof window !== 'undefined') setInterval(() => { for (const retime of clocks) retime(true); }, 60000);
  // A subagent can make hundreds of calls; the latest of them are drawn.
  const SUB_SHOWN = 200;

  function textOf(content) {
    if (typeof content === 'string') return content;
    if (!Array.isArray(content)) return '';
    return content.filter(b => b && b.type === 'text' && typeof b.text === 'string').map(b => b.text).join('\n');
  }

  function resultText(content) {
    if (typeof content === 'string') return content;
    if (!Array.isArray(content)) return content == null ? '' : JSON.stringify(content);
    return content.map(b => {
      if (b && b.type === 'text') return b.text || '';
      if (b && b.type === 'image') return '[image]';
      if (b && b.type === 'document') return b.title ? `[PDF: ${b.title}]` : '[PDF]';
      return JSON.stringify(b);
    }).join('\n');
  }

  function reasoningBase(uuid) {
    if (typeof uuid !== 'string' || !uuid) return '';
    return uuid.replace(/:t\.\d+$/, ':t');
  }

  function appendThinking(prev, text, uuid) {
    if (prev.text && text) {
      const same = Boolean(prev.uuid && uuid && reasoningBase(prev.uuid) === reasoningBase(uuid));
      if (same) {
        if (!/\s$/.test(prev.text) && !/^\s/.test(text)) prev.text += ' ';
      } else {
        prev.text += '\n\n';
      }
    }
    prev.text += text;
    if (uuid) prev.uuid = uuid;
  }

  class ChatModel {
    // `now` is the viewer's clock, for what is said from here before the session's own line of it comes back.
    // Without one, times come from the session's lines alone.
    constructor(now) {
      this.now = typeof now === 'function' ? now : null;
      this.catalog = { models: [], commands: [], modes: MODES, agent: 'Claude', reload: false, audio: false, mcp: false, fork: false, rewind: false, bgTasks: false, cd: false, btw: false };
      this.settings = { mode: '', model: '', effort: '', resume: '' };
      this.goal = null;
      this.usage = null;
      this.rateLimits = null;
      this.turnDiff = '';
      this.queueCount = 0;
      this.bgTasks = [];
      this.reset();
    }

    reset() {
      this.items = [];
      this.dirty = new Set();
      this.tools = new Map();
      this.requests = new Map();
      this.guardianReviews = new Map();
      this.pending = [];
      this.drafts = [];
      this.current = null;
      this.busy = false;
      this.model = '';
      this.ended = null;
      this.cleared = true;
      // The oldest message shown, by its place in the transcript or (for one that arrived live) its uuid; and
      // whether the host has said there is conversation before it.
      this.oldest = null;
      this.earlier = false;
      // Results whose call is not shown: it is in conversation not loaded yet, and gets its result when that is.
      this.orphans = new Map();
      // When the conversation was last heard from, and the time waiting to be said ahead of whatever comes next
      // (the conversation's start, or where it picks up after a pause).
      this.lastAt = null;
      this.markAt = null;
      this.swarm = null;
      this.posted = new Set();
      this.steps = null;
      this.stepsRev = 0;
      this._taskSeq = 0;
      this.usage = null;
      this.turnDiff = '';
      this.queueCount = 0;
      this.bgTasks = [];
    }

    // Something was said at `at`. Times that go backwards (a queued message, results of calls made together) are
    // not a pause and do not move the clock.
    clock(at) {
      if (at === null || (this.lastAt !== null && at <= this.lastAt)) return;
      if (pauseBefore(this.lastAt, at)) this.markAt = at;
      this.lastAt = at;
    }

    add(item) {
      if (this.markAt !== null) {
        const mark = { kind: 'time', at: this.markAt };
        this.markAt = null;
        this.items.push(mark);
        this.dirty.add(mark);
      }
      this.items.push(item);
      this.dirty.add(item);
      return item;
    }

    // A tool call is drawn inside its run, and a subagent's call inside the call that started the subagent:
    // what gets repainted is the row that holds it.
    // `rev` counts the changes to a call (its own and those under it), so a run can tell which of its calls to draw again.
    touch(item) {
      let root = item;
      while (root.parent) root = root.parent;
      root.rev = (root.rev || 0) + 1;
      this.dirty.add(root.run || root);
    }

    // What to ask the host for to get the conversation before the oldest message shown; null when nothing is shown.
    // The place is sent with the uuid when both are known: the host checks one against the other, since a place
    // names a message only in the file it was read from.
    historyAsk() {
      if (!this.oldest) return null;
      const { at, uuid } = this.oldest;
      if (at !== null) return uuid ? { before: at, uuid } : { before: at };
      return uuid ? { uuid } : null;
    }

    // A page of earlier conversation, put ahead of what is shown. `next` is where the page before it ends, or null
    // when this is the start. A call left without its result at the page's edge is shown as not having finished.
    prepend(lines, next) {
      const older = new ChatModel();
      for (const line of lines) older.durable(line);
      // One card for the swarm, where its earliest roster put it, saying what the newest says; and no post twice.
      if (older.swarm && this.swarm) {
        Object.assign(older.swarm, { title: this.swarm.title, members: this.swarm.members, ended: this.swarm.ended });
        this.remove(this.swarm);
        this.swarm = older.swarm;
      } else if (older.swarm) this.swarm = older.swarm;
      older.items = older.items.filter(i => i.kind !== 'post' || !this.posted.has(i.seq));
      for (const seq of older.posted) this.posted.add(seq);
      for (const [id, tool] of older.tools) {
        if (!tool.result) {
          const late = this.orphans.get(id);
          if (late) { tool.result = late; this.orphans.delete(id); } else tool.stopped = true;
        }
        if (!this.tools.has(id)) this.tools.set(id, tool);
      }
      for (const [id, result] of older.orphans) this.orphans.set(id, result);
      // What is shown began with its time, as any start does. With the conversation before it in place that time
      // stays only if there was a pause there; and a pause the page ended on is said where the shown part begins.
      const top = this.items[0];
      if (top && top.kind === 'time') {
        if (older.lastAt !== null && older.markAt === null && !pauseBefore(older.lastAt, top.at)) this.remove(top);
      } else if (older.markAt !== null && top) {
        older.items.push({ kind: 'time', at: older.markAt });
      }
      // A run of calls cut in two by where the page ends is one run again.
      const seam = older.items[older.items.length - 1], first = this.items[0];
      if (seam && first && seam.kind === 'tools' && first.kind === 'tools') {
        for (const tool of seam.tools) tool.run = first;
        first.tools = seam.tools.concat(first.tools);
        older.items.pop();
        this.dirty.add(first);
      } else if (seam && first && seam.kind === 'thinking' && first.kind === 'thinking' && !seam.draft && !first.draft) {
        const merged = { ...seam };
        appendThinking(merged, first.text, first.uuid || '');
        first.text = merged.text;
        first.uuid = merged.uuid;
        older.items.pop();
        this.dirty.add(first);
      }
      this.items = older.items.concat(this.items);
      for (const item of older.items) this.dirty.add(item);
      if (older.oldest) this.oldest = older.oldest;
      this.earlier = typeof next === 'number';
      return older.items.length;
    }

    get waiting() {
      for (const r of this.requests.values()) if (r.open) return true;
      return false;
    }

    // A message typed here, shown at once and matched with the session's own copy when that arrives.
    // `images` are this viewer's own previews of what was attached; `docs` are attached PDF filenames.
    sent(text, images, docs, audios) {
      const at = this.now ? this.now() : null;
      this.clock(at);
      const item = this.add({ kind: 'user', text, images: images || [], docs: docs || [], audios: audios || [], pending: true, at });
      this.pending.push(item);
      return item;
    }

    setCatalog(frame) {
      // The modes and the name are the agent's: Claude's are the ones known here, and another agent's host says its own.
      this.catalog = {
        models: Array.isArray(frame.models) ? frame.models : [],
        commands: Array.isArray(frame.commands) ? frame.commands : [],
        modes: Array.isArray(frame.modes) && frame.modes.every(m => Array.isArray(m) && m.length >= 2) ? frame.modes : MODES,
        agent: typeof frame.agent === 'string' && frame.agent ? frame.agent : 'Claude',
        // Whether this host can have the agent read its commands and skills from disk again (`/skills reload`).
        reload: frame.reload === true,
        audio: frame.audio === true,
        mcp: frame.mcp === true,
        fork: frame.fork === true,
        rewind: frame.rewind === true,
        bgTasks: frame.bgTasks === true,
        cd: frame.cd === true,
        btw: frame.btw === true,
      };
    }

    setSettings(frame) {
      this.settings = { mode: frame.mode || '', model: frame.model || '', effort: frame.effort || '', resume: frame.resume || '' };
      if (this.settings.model) this.model = this.settings.model;
    }

    setGoal(frame) {
      const g = frame && frame.goal && typeof frame.goal === 'object' ? frame.goal : null;
      if (!g || (!g.objective && !g.status)) { this.goal = null; return; }
      this.goal = {
        objective: String(g.objective || ''),
        status: String(g.status || ''),
        tokenBudget: typeof g.tokenBudget === 'number' && g.tokenBudget > 0 ? g.tokenBudget : null,
        tokensUsed: typeof g.tokensUsed === 'number' && g.tokensUsed >= 0 ? g.tokensUsed : 0,
        timeUsedSeconds: typeof g.timeUsedSeconds === 'number' && g.timeUsedSeconds >= 0 ? g.timeUsedSeconds : 0,
        createdAt: typeof g.createdAt === 'number' ? g.createdAt : 0,
        updatedAt: typeof g.updatedAt === 'number' ? g.updatedAt : 0,
      };
    }

    setUsage(frame) {
      if (!frame || typeof frame !== 'object') { this.usage = null; return; }
      const contextTokens = typeof frame.contextTokens === 'number' && frame.contextTokens > 0 ? frame.contextTokens : 0;
      const contextWindow = typeof frame.contextWindow === 'number' && frame.contextWindow > 0 ? frame.contextWindow : 0;
      const totalTokens = typeof frame.totalTokens === 'number' && frame.totalTokens > 0 ? frame.totalTokens : 0;
      if (!contextTokens && !contextWindow && !totalTokens) { this.usage = null; return; }
      this.usage = {
        contextTokens,
        contextWindow,
        totalTokens,
        inputTokens: typeof frame.inputTokens === 'number' ? frame.inputTokens : 0,
        cachedInputTokens: typeof frame.cachedInputTokens === 'number' ? frame.cachedInputTokens : 0,
        outputTokens: typeof frame.outputTokens === 'number' ? frame.outputTokens : 0,
        reasoningOutputTokens: typeof frame.reasoningOutputTokens === 'number' ? frame.reasoningOutputTokens : 0,
      };
    }

    setRateLimits(frame) {
      if (!frame || typeof frame !== 'object' || (!frame.primary && !frame.secondary && !frame.credits)) { this.rateLimits = null; return; }
      this.rateLimits = {
        limitId: String(frame.limitId || ''),
        limitName: String(frame.limitName || ''),
        primary: frame.primary && typeof frame.primary === 'object' ? frame.primary : null,
        secondary: frame.secondary && typeof frame.secondary === 'object' ? frame.secondary : null,
        credits: frame.credits && typeof frame.credits === 'object' ? frame.credits : null,
      };
    }

    setTurnDiff(frame) {
      this.turnDiff = frame && typeof frame.diff === 'string' ? frame.diff : '';
    }

    setQueue(frame) {
      this.queueCount = frame && typeof frame.count === 'number' && frame.count > 0 ? Math.floor(frame.count) : 0;
    }

    setBgTasks(frame) {
      const list = frame && Array.isArray(frame.tasks) ? frame.tasks : [];
      this.bgTasks = list.filter(t => t && typeof t.id === 'string' && t.id).map(t => ({
        id: t.id,
        type: String(t.type || ''),
        subagent: String(t.subagent || ''),
        description: String(t.description || ''),
        canOutput: t.canOutput === true,
      }));
    }

    // A line kept in the host's scrollback: the conversation itself.
    durable(line) {
      if (!line || typeof line !== 'object') return;
      // (A message kept only because its turn was cut off is in the scrollback alone: no host can find the page before it.)
      if (this.oldest === null && (line.type === 'user' || line.type === 'assistant') && !line.parent_tool_use_id && !line.partial)
        this.oldest = { at: typeof line.at === 'number' ? line.at : null, uuid: typeof line.uuid === 'string' ? line.uuid : '' };
      if ((line.type === 'user' || line.type === 'assistant') && !line.parent_tool_use_id) this.clock(stampOf(line));
      switch (line.type) {
        case 'user': this.user(line); break;
        case 'assistant': this.assistant(line); break;
        case 'control_request': this.request(line); break;
        case 'control_response': this.answered(line); break;
        case 'control_cancel_request': this.close(line.request_id, 'cancelled'); break;
        case 'result': this.result(line); break;
        case 'system': this.system(line); break;
        case 'host': this.add({ kind: 'note', tone: line.subtype === 'stderr' ? 'error' : 'plain', text: String(line.text || '') }); break;
      }
    }

    // A line only viewers attached at the time get: token deltas and turn bookkeeping.
    live(line) {
      if (!line || typeof line !== 'object') return;
      if (line.type === 'system' && line.subtype === 'init') {
        if (line.model) this.model = line.model;
        this.busy = true;
        return;
      }
      if (line.type === 'system' && (line.subtype === 'tool_output_delta' || line.subtype === 'tool_progress')) {
        this.system(line);
        return;
      }
      if (line.type === 'control_response') {
        // A setting the CLI refused to change: said once, here, to whoever is watching.
        const r = line.response || {};
        if (r.subtype === 'error' && String(r.request_id || '').startsWith(SET_PREFIX)) this.add({ kind: 'note', tone: 'error', text: String(r.error || 'The setting was not changed') });
        return;
      }
      if (line.type !== 'stream_event' || line.parent_tool_use_id) return;
      const ev = line.event || {};
      if (ev.type === 'message_start') this.settleDrafts();
      else if (ev.type === 'content_block_start') {
        const kind = ev.content_block && ev.content_block.type;
        this.current = null;
        if (kind === 'text' || kind === 'thinking') {
          // A reply that starts to arrive is being said now: its own line, with its time, comes when it is whole.
          this.clock(this.now ? this.now() : null);
          this.current = this.add({ kind: kind === 'text' ? 'assistant' : 'thinking', text: '', draft: true });
          this.drafts.push(this.current);
        }
      } else if (ev.type === 'content_block_delta' && this.current) {
        const d = ev.delta || {};
        const more = d.type === 'text_delta' ? d.text : d.type === 'thinking_delta' ? d.thinking : '';
        if (more) { this.current.text += more; this.touch(this.current); }
      }
    }

    user(line) {
      const content = line.message ? line.message.content : '';
      if (Array.isArray(content)) {
        let handled = false;
        for (const b of content) {
          if (!b || b.type !== 'tool_result') continue;
          handled = true;
          const tool = this.tools.get(b.tool_use_id);
          if (!tool) {
            if (!line.parent_tool_use_id) this.orphans.set(b.tool_use_id, { text: resultText(b.content), error: !!b.is_error });
            continue;
          }
          tool.result = { text: resultText(b.content), error: !!b.is_error };
          this.touch(tool);
        }
        if (handled) return;
      }
      // What is left of a subagent's side is the job it was handed, which its call already shows.
      if (line.parent_tool_use_id) return;
      const text = textOf(content);
      const imageCount = Array.isArray(content) ? content.filter(b => b && b.type === 'image').length : 0;
      const docBlocks = Array.isArray(content) ? content.filter(b => b && b.type === 'document') : [];
      const docCount = docBlocks.length;
      const docs = docBlocks.map(b => typeof b.title === 'string' && b.title.trim() ? b.title.trim() : '').filter(Boolean);
      const audioBlocks = Array.isArray(content) ? content.filter(b => b && b.type === 'audio') : [];
      const audioCount = audioBlocks.length;
      const audios = audioBlocks.map(b => typeof b.title === 'string' && b.title.trim() ? b.title.trim() : '').filter(Boolean);
      if (!text && !imageCount && !docCount && !audioCount) return;
      const lead = text.trim();
      if (lead.startsWith(INTERRUPTED)) { this.settleDrafts(); this.add({ kind: 'note', tone: 'plain', text: 'Interrupted' }); return; }
      if (line.compactSummary) { this.add({ kind: 'note', tone: 'plain', text: 'Earlier conversation was summarized', detail: text }); return; }
      // What a local command printed ("Set model to …") comes back as if it had been typed: it is a note. Other markup is for the model alone.
      const printed = /^<local-command-stdout>([\s\S]*?)<\/local-command-stdout>\s*$/.exec(lead);
      if (printed) { if (printed[1].trim()) this.add({ kind: 'note', tone: 'plain', text: printed[1].trim() }); return; }
      if (lead.startsWith('<')) return;
      if (!line.isReplay && !line.history) {
        // Said by the CLI on the person's behalf (a finished background task).
        this.add({ kind: 'note', tone: 'plain', text: text.length > 300 ? text.slice(0, 300) + '…' : text });
        return;
      }
      if (!line.history) this.busy = true;
      const uuid = typeof line.uuid === 'string' ? line.uuid : '';
      const turnId = typeof line.turn_id === 'string' ? line.turn_id : '';
      const i = this.pending.findIndex(p => p.text === text && (p.images || []).length === imageCount && (p.docs || []).length === docCount && (p.audios || []).length === audioCount);
      if (i >= 0) {
        const item = this.pending.splice(i, 1)[0];
        item.pending = false;
        item.confirmed = true;
        if (uuid) item.uuid = uuid;
        if (turnId) item.turnId = turnId;
        item.at = stampOf(line) ?? item.at;
        this.touch(item);
        return;
      }
      this.add({ kind: 'user', text, imageCount, docCount, docs, audioCount, audios, uuid, turnId, history: !!line.history, at: stampOf(line) });
    }

    // What a subagent does while it runs, kept under the call that started it.
    sub(line) {
      const parent = this.tools.get(line.parent_tool_use_id);
      if (!parent) return;
      const content = line.message && Array.isArray(line.message.content) ? line.message.content : [];
      const children = parent.children || (parent.children = []);
      for (const b of content) {
        if (!b) continue;
        if (b.type === 'tool_use') {
          const child = { kind: 'tool', id: b.id, name: b.name || 'tool', input: b.input || {}, result: null, request: null, parent };
          children.push(child);
          this.tools.set(b.id, child);
        } else if (b.type === 'text' && b.text) children.push({ kind: 'said', text: b.text, parent });
      }
      this.touch(parent);
    }

    assistant(line) {
      if (line.parent_tool_use_id) { this.sub(line); return; }
      if (!line.history) this.busy = true;
      const content = line.message && Array.isArray(line.message.content) ? line.message.content : [];
      for (const b of content) {
        if (!b) continue;
        if (b.type === 'text' || b.type === 'thinking') {
          const kind = b.type === 'text' ? 'assistant' : 'thinking';
          const text = (b.type === 'text' ? b.text : b.thinking) || '';
          const uuid = typeof line.uuid === 'string' ? line.uuid : '';
          const at = this.drafts.findIndex(d => d.kind === kind);
          if (at >= 0) {
            const draft = this.drafts.splice(at, 1)[0];
            if (this.current === draft) this.current = null;
            draft.text = text || draft.text;
            draft.uuid = uuid;
            this.settle(draft);
          } else if (text.trim()) {
            const last = this.items[this.items.length - 1];
            if (kind === 'thinking' && this.markAt === null && last && last.kind === 'thinking' && !last.draft) {
              appendThinking(last, text, uuid);
              this.touch(last);
            } else {
              this.add({ kind, text, uuid });
            }
          }
        } else if (typeof b.type === 'string' && b.type.endsWith('_tool_result') && b.tool_use_id) {
          const ran = this.tools.get(b.tool_use_id);
          if (ran) { ran.result = serverResult(b); this.touch(ran); }
        } else if (b.type === 'tool_use' || b.type === 'server_tool_use') {
          const named = b.type === 'server_tool_use' ? SERVER_TOOLS[b.name] || b.name : b.name;
          const tool = { kind: 'tool', id: b.id, name: named || 'tool', input: b.input || {}, result: null, request: null };
          // A call read back from the transcript was made by a process that is gone: with no result there, it never finished.
          if (line.history) tool.stopped = true;
          this.tools.set(b.id, tool);
          // A question and a plan are things to answer and stand alone, and so does a subagent, whose line says
          // what it is doing now. Every other call joins the run of calls it is part of, so a turn that reads
          // twenty files is one line to look past, not twenty.
          const last = this.items[this.items.length - 1];
          if (SOLO_TOOLS.has(tool.name)) this.add(tool);
          else if (last && last.kind === 'tools') { last.tools.push(tool); tool.run = last; this.touch(last); }
          else { tool.run = this.add({ kind: 'tools', tools: [tool] }); }
          this.noteStepsFromTool(tool.name, tool.input);
        }
      }
    }

    noteStepsFromTool(name, input) {
      if (!input || typeof input !== 'object') return;
      if (name === 'update_steps' && Array.isArray(input.steps)) {
        this.setSteps(input.steps, '');
      } else if (name === 'TodoWrite' && Array.isArray(input.todos)) {
        this.setSteps(input.todos, '');
      } else if (name === 'TaskCreate' && typeof input.subject === 'string' && input.subject.trim()) {
        const id = String(++this._taskSeq);
        const cur = this.steps && this.steps.source === 'tasks' ? this.steps.items.slice() : [];
        cur.push({ id, title: input.subject.trim(), activeForm: typeof input.activeForm === 'string' ? input.activeForm.trim() : '', status: 'pending' });
        this.steps = { explanation: '', items: cur, source: 'tasks' };
        this.stepsRev++;
      } else if (name === 'TaskUpdate' && input.taskId != null && this.steps && this.steps.source === 'tasks') {
        const id = String(input.taskId);
        const items = this.steps.items.slice();
        const idx = items.findIndex(s => s.id === id);
        if (idx < 0) return;
        const st = normalizeStepStatus(input.status);
        if (input.status === 'deleted') items.splice(idx, 1);
        else {
          const next = Object.assign({}, items[idx]);
          if (typeof input.subject === 'string' && input.subject.trim()) next.title = input.subject.trim();
          if (typeof input.activeForm === 'string') next.activeForm = input.activeForm.trim();
          if (input.status) next.status = st;
          items[idx] = next;
        }
        this.steps = items.length ? { explanation: '', items, source: 'tasks' } : null;
        this.stepsRev++;
      }
    }

    setSteps(rawSteps, explanation) {
      const items = normalizeSteps(rawSteps);
      this.steps = items.length ? { explanation: String(explanation || ''), items, source: 'list' } : null;
      this.stepsRev++;
    }

    settle(draft) {
      draft.draft = false;
      this.touch(draft);
      // White space alone is not a message: an agent can begin one with a blank line and say the rest as another.
      if (!draft.text.trim()) { this.remove(draft); return; }
      if (draft.kind === 'thinking') {
        const i = this.items.indexOf(draft);
        const prev = i > 0 ? this.items[i - 1] : null;
        if (prev && prev.kind === 'thinking' && !prev.draft) {
          appendThinking(prev, draft.text, draft.uuid || '');
          this.touch(prev);
          this.remove(draft);
        }
      }
    }

    // The socket was attached again. A host that says what is being said to whoever attaches (HOST_REPLAYS) says
    // it whole, so what this viewer had of it is dropped: it may have missed part while it was away. From an older
    // host nothing would replace it, and it stays.
    attached(hostRevision) {
      if (hostRevision < HOST_REPLAYS) return;
      for (const d of this.drafts) this.remove(d);
      this.drafts = [];
      this.current = null;
    }

    // Drafts whose finished message never came (an interrupt) stay as what was said so far.
    settleDrafts() {
      for (const d of this.drafts) this.settle(d);
      this.drafts = [];
      this.current = null;
    }

    remove(item) {
      const i = this.items.indexOf(item);
      if (i >= 0) this.items.splice(i, 1);
      item.removed = true;
      this.dirty.add(item);
    }

    request(line) {
      const req = line.request || {};
      if (req.subtype === 'elicitation') {
        const server = String(req.mcp_server_name || 'MCP');
        const message = String(req.message || '');
        const url = String(req.url || '');
        const questions = [];
        const schema = req.requested_schema && typeof req.requested_schema === 'object' ? req.requested_schema : null;
        const props = schema && schema.properties && typeof schema.properties === 'object' ? schema.properties : null;
        const order = Array.isArray(req.property_order) && req.property_order.length ? req.property_order : props ? Object.keys(props) : [];
        if (props) {
          for (const key of order) {
            const prop = props[key];
            if (!prop || typeof prop !== 'object') continue;
            const label = String(prop.title || prop.description || key);
            const options = [];
            if (Array.isArray(prop.enum)) {
              for (const v of prop.enum) if (typeof v === 'string' && v) options.push({ id: v, label: v });
            } else if (prop.type === 'boolean') {
              options.push({ id: 'true', label: 'Yes' }, { id: 'false', label: 'No' });
            }
            questions.push({ key, header: `MCP: ${server}`, question: label, options, multiSelect: false });
          }
        }
        if (!questions.length) {
          const prompt = (message || `MCP server ${server} requests input.`) + (url ? `\n${url}` : '');
          questions.push({ key: 'confirm', header: `MCP: ${server}`, question: prompt, options: [{ id: 'accept', label: 'Accept' }], multiSelect: false });
        }
        const input = { questions };
        const toolId = req.elicitation_id || line.request_id;
        let tool = this.tools.get(toolId);
        if (!tool) {
          tool = this.add({ kind: 'tool', id: toolId, name: 'AskUserQuestion', input, result: null, request: null });
          this.tools.set(tool.id, tool);
        }
        tool.request = {
          id: line.request_id, kind: 'elicitation', elicitationId: req.elicitation_id || '',
          input, description: message, open: true, decision: '', answers: null, suggestions: [], granted: [],
        };
        this.requests.set(line.request_id, tool.request);
        tool.request.tool = tool;
        this.touch(tool);
        return;
      }
      if (req.subtype !== 'can_use_tool') return;
      let tool = this.tools.get(req.tool_use_id);
      if (!tool) {
        tool = this.add({ kind: 'tool', id: req.tool_use_id || line.request_id, name: req.tool_name || 'tool', input: req.input || {}, result: null, request: null });
        this.tools.set(tool.id, tool);
      } else if (req.tool_name === 'AskUserQuestion') {
        tool.name = 'AskUserQuestion';
        if (req.input && Array.isArray(req.input.questions) && req.input.questions.length) tool.input = req.input;
      }
      tool.request = { id: line.request_id, input: req.input || {}, description: req.description || '', open: true, decision: '', answers: null,
        suggestions: Array.isArray(req.permission_suggestions) ? req.permission_suggestions : [], granted: [] };
      this.requests.set(line.request_id, tool.request);
      tool.request.tool = tool;
      this.touch(tool);
    }

    answered(line) {
      const r = line.response || {};
      const inner = r.response || {};
      const req = this.requests.get(r.request_id);
      if (!req) return;
      req.open = false;
      if (typeof inner.action === 'string') {
        req.decision = inner.action === 'accept' ? 'allow' : 'deny';
        req.answers = inner.content && typeof inner.content === 'object' ? inner.content : null;
      } else {
        req.decision = r.subtype === 'error' ? 'deny' : inner.behavior || 'allow';
        req.answers = inner.updatedInput && inner.updatedInput.answers ? inner.updatedInput.answers : null;
      }
      req.granted = Array.isArray(inner.updatedPermissions) ? inner.updatedPermissions : [];
      this.touch(req.tool);
    }

    close(requestId, decision) {
      const req = this.requests.get(requestId);
      if (!req || !req.open) return;
      req.open = false;
      req.decision = decision;
      this.touch(req.tool);
    }

    result(line) {
      this.busy = false;
      this.settleDrafts();
      // A local command (/context, /effort) is never echoed, so its bubble has nothing to be matched with: the
      // end of the turn settles it. It stays matchable for one more turn, in case its echo was only late.
      this.pending = this.pending.filter(p => !p.settled);
      for (const p of this.pending) { p.pending = false; p.settled = true; this.touch(p); }
      for (const [id, req] of this.requests) if (req.open) this.close(id, 'cancelled');
      // The host can say which calls the turn leaves running (a command an agent sent to the background).
      const running = new Set(Array.isArray(line.running) ? line.running : []);
      for (const tool of this.tools.values()) {
        // A subagent left running in the background outlives the turn, and so do its calls. So does a timer
        // (Antigravity's Schedule): the turn ends with it still to fire, and it reports when it has.
        if (tool.result || tool.stopped || (tool.parent && taskRunning(tool.parent)) || OUTLIVES_TURN.has(tool.name) || running.has(tool.id)) continue;
        tool.stopped = true;
        this.touch(tool);
      }
      if (line.is_error && line.subtype !== 'error_during_execution') {
        const text = typeof line.result === 'string' && line.result ? line.result : String(line.subtype || 'error').replace(/_/g, ' ');
        this.add({ kind: 'note', tone: 'error', text });
      }
    }

    roster(line) {
      const members = (Array.isArray(line.members) ? line.members : []).filter(m => m && typeof m.name === 'string').map(m => ({
        name: m.name, role: String(m.role || ''), state: String(m.state || ''), activity: String(m.activity || ''),
        steps: typeof m.steps === 'number' ? m.steps : 0, failed: m.failed === true,
      }));
      const title = String(line.title || '');
      if (!this.swarm) { this.swarm = this.add({ kind: 'swarm', title, members, ended: false }); return; }
      this.swarm.title = title;
      this.swarm.members = members;
      this.touch(this.swarm);
    }

    post(line) {
      const seq = Number(line.seq);
      if (!Number.isFinite(seq) || this.posted.has(seq)) return;
      this.posted.add(seq);
      const at = stampOf(line);
      this.clock(at);
      this.add({ kind: 'post', seq, agent: String(line.agent || ''), text: String(line.text || ''), at });
    }

    system(line) {
      if (line.subtype === 'plan_steps') { this.setSteps(line.steps, line.explanation); return; }
      if (line.subtype === 'tool_output_delta') {
        const tool = this.tools.get(line.tool_use_id);
        if (!tool || tool.result) return;
        const delta = String(line.delta || '');
        if (!delta) return;
        const next = (tool.liveOutput || '') + delta;
        tool.liveOutput = next.length > 16000 ? next.slice(next.length - 16000) : next;
        this.touch(tool);
        return;
      }
      if (line.subtype === 'tool_progress') {
        const tool = this.tools.get(line.tool_use_id);
        if (!tool || tool.result) return;
        const msg = String(line.message || '').trim();
        if (!msg) return;
        tool.liveProgress = msg;
        this.touch(tool);
        return;
      }
      if (line.subtype === 'guardian_denied') {
        const tool = this.tools.get(line.tool_use_id);
        if (!tool) return;
        const reviewId = String(line.review_id || '');
        tool.guardian = {
          reviewId,
          status: String(line.status || 'denied'),
          riskLevel: String(line.risk_level || ''),
          rationale: String(line.rationale || ''),
          approved: false,
        };
        if (reviewId) this.guardianReviews.set(reviewId, tool);
        this.touch(tool);
        return;
      }
      if (line.subtype === 'guardian_approved') {
        const tool = this.guardianReviews.get(String(line.review_id || ''));
        if (!tool || !tool.guardian) return;
        tool.guardian.approved = true;
        this.touch(tool);
        return;
      }
      if (line.subtype === 'elicitation_complete') {
        const eid = String(line.elicitation_id || '');
        for (const [rid, req] of this.requests) {
          if (req.open && req.kind === 'elicitation' && (!eid || req.elicitationId === eid)) this.close(rid, 'cancelled');
        }
        return;
      }
      if (line.subtype === 'swarm_roster') { this.roster(line); return; }
      if (line.subtype === 'swarm_post') { this.post(line); return; }
      if (line.subtype === 'task_started' || line.subtype === 'task_progress' || line.subtype === 'task_notification') {
        // A subagent (or a command left running) reports as a task of the call that started it.
        const tool = this.tools.get(line.tool_use_id);
        if (!tool) return;
        const task = tool.task || (tool.task = { description: '', last: '', uses: 0, status: 'running', background: false });
        // A subagent that has reported can be set going again (Antigravity's are messaged and answer): it is at work once more.
        if (line.subtype === 'task_started') { task.description = String(line.description || ''); task.background = !!line.is_backgrounded; task.status = 'running'; }
        else if (line.subtype === 'task_progress') {
          if (line.description) task.last = String(line.description);
          if (line.usage && typeof line.usage.tool_uses === 'number') task.uses = line.usage.tool_uses;
        } else task.status = String(line.status || 'completed');
        this.touch(tool);
        return;
      }
      if (line.subtype === 'compact_boundary') this.add({ kind: 'note', tone: 'plain', text: 'Conversation compacted' });
      else if (line.subtype === 'scheduled_task_fire') {
        const text = String(line.content || '').trim();
        this.add({ kind: 'note', tone: 'plain', text: text ? `Scheduled task: ${text.length > 240 ? text.slice(0, 239) + '…' : text}` : 'Scheduled task fired' });
      }
      else if (line.subtype === 'api_error' || line.subtype === 'api_retry') {
        const why = (line.error && (line.error.message || line.error.type)) || line.message || 'API error';
        this.add({ kind: 'note', tone: 'error', text: String(why) });
      }
    }

    exited(code) {
      this.ended = code;
      this.busy = false;
      this.settleDrafts();
      for (const [id, req] of this.requests) if (req.open) this.close(id, 'cancelled');
      // Nothing outlives the session: not a call cut off in the middle of a turn, not a timer still to fire, not a
      // subagent left in the background.
      for (const tool of this.tools.values()) {
        if (tool.stopped || (tool.result && !taskRunning(tool))) continue;
        tool.stopped = true;
        this.touch(tool);
      }
      if (this.swarm && !this.swarm.ended) { this.swarm.ended = true; this.touch(this.swarm); }
    }

    get state() {
      if (this.ended !== null) return 'ended';
      if (this.waiting) return 'waiting';
      return this.busy ? 'busy' : 'idle';
    }
  }

  // ---- what a viewer sends ----

  const Wire = {
    // `content` is the text, or text and image/document blocks when something was attached.
    user: content => JSON.stringify({ type: 'user', message: { role: 'user', content }, parent_tool_use_id: null, session_id: '' }),
    content: (text, attachments) => !attachments || !attachments.length ? text
      : (text ? [{ type: 'text', text }] : []).concat(attachments.map(a =>
        a.kind === 'document' || a.mediaType === 'application/pdf'
          ? Object.assign({ type: 'document', source: { type: 'base64', media_type: a.mediaType || 'application/pdf', data: a.data } }, a.name ? { title: a.name } : {})
          : a.kind === 'audio' || (typeof a.mediaType === 'string' && a.mediaType.startsWith('audio/'))
            ? Object.assign({ type: 'audio', source: { type: 'base64', media_type: a.mediaType || 'audio/mpeg', data: a.data } }, a.name ? { title: a.name } : {})
            : { type: 'image', source: { type: 'base64', media_type: a.mediaType, data: a.data } })),
    // A change to the running session: set_model {model}, set_permission_mode {mode}, apply_flag_settings {settings:{effortLevel}}.
    set: (subtype, fields) => JSON.stringify({ type: 'control_request', request_id: SET_PREFIX + Date.now().toString(36) + Math.random().toString(36).slice(2, 8), request: Object.assign({ subtype }, fields) }),
    interrupt: () => JSON.stringify({ type: 'control_request', request_id: 'interrupt-' + Date.now().toString(36) + Math.random().toString(36).slice(2, 8), request: { subtype: 'interrupt' } }),
    // `permissions` go with the answer: a mode to continue in, or the rule that makes this the last time it is asked.
    // `elicit` carries exact per-field picks for ACP elicitation forms so commas in option labels stay lossless.
    allow: (request, answers, permissions, elicit) => JSON.stringify({
      type: 'control_response',
      response: {
        subtype: 'success',
        request_id: request.id,
        response: request.kind === 'elicitation'
          ? { action: 'accept', content: elicit || answers || {} }
          : Object.assign(
            { behavior: 'allow', updatedInput: answers ? Object.assign({}, request.input, { answers }, elicit ? { elicit } : {}) : request.input },
            permissions && permissions.length ? { updatedPermissions: permissions } : {}),
      },
    }),
    deny: (request, message) => JSON.stringify({
      type: 'control_response',
      response: {
        subtype: 'success',
        request_id: request.id,
        response: request.kind === 'elicitation'
          ? { action: 'decline' }
          : { behavior: 'deny', message: message || 'The user declined this.' },
      },
    }),
  };

  // Splits the host's byte stream into lines. A scrollback that no longer starts at its first byte
  // starts mid-line; that fragment is dropped.
  class LineReader {
    constructor(skipFirst) { this.decoder = new TextDecoder('utf-8'); this.rest = ''; this.skip = !!skipFirst; }
    push(bytes) {
      this.rest += this.decoder.decode(bytes, { stream: true });
      const out = [];
      let i;
      while ((i = this.rest.indexOf('\n')) >= 0) {
        const line = this.rest.slice(0, i);
        this.rest = this.rest.slice(i + 1);
        if (this.skip) { this.skip = false; continue; }
        if (!line.trim()) continue;
        try { out.push(JSON.parse(line)); } catch { }
      }
      return out;
    }
  }

  // The one-line description beside a tool's name.
  // A command the host gives a `summary` of (Antigravity says what each of its commands is for) is shown by that:
  // a reader follows "Check the deploy status" where a hundred characters of shell say nothing at a glance.
  function briefIsProse(input) {
    return !!input && typeof input.command === 'string' && !!input.command && typeof input.summary === 'string' && !!input.summary.trim();
  }

  // A first sentence shorter than this ("Okay.", "That timed out.") says too little to stand for the thought, and
  // the line has room for the next one.
  const GIST_LEAST = 40, GIST_MOST = 120;
  // Only the start of a thought is read for it: this runs each time a thought being written is drawn again.
  const GIST_READ = 600;

  // What a thought is about, for the line that stands for it while it is folded: its first sentence, or its heading.
  function thoughtGist(text) {
    // What a line is about, without what marks it as a heading, a quote or a list item, or sets all of it in bold.
    const bare = l => l.replace(/^(?:#+|>+|[-*+]|\d+[.)])\s+/, '').replace(/^(\*\*|__|\*|_)(.+)\1$/, '$2');
    // The edge of a code block and a rule are not lines of the thought.
    const lines = String(text || '').slice(0, GIST_READ).split('\n').map(l => l.trim()).filter(l => l && !/^(?:```|~~~|-{3,}$|\*{3,}$|_{3,}$)/.test(l));
    // A first line that only announces the next ("Initial thoughts:") is read with it.
    const first = lines.length > 1 && lines[0].endsWith(':') ? bare(lines[0]) + ' ' + bare(lines[1]) : bare(lines[0] || '');
    let s = first.replace(/\*\*([^*]+)\*\*/g, '$1').replace(/`([^`]*)`/g, '$1').replace(/\s+/g, ' ').trim();
    // Where a sentence ends: a stop with a capital after it. Not the dots in "v1.2.3" or "e.g. the", and not the
    // stop after an initial or a short form ("U.S. Navy", "vs. The").
    const stop = /[.!?](?=\s+[A-Z"'(\[])/g;
    for (let m; (m = stop.exec(s));) {
      if (m.index < GIST_LEAST) continue;
      if (m[0] === '.' && /(?:^|[\s(.])(?:[A-Za-z]|vs|etc|cf|approx)$/i.test(s.slice(0, m.index))) continue;
      s = s.slice(0, m.index + 1);
      break;
    }
    if (s.length <= GIST_MOST) return s;
    // Cut between characters, never through one that takes two units (an emoji).
    const cut = /[\uD800-\uDBFF]/.test(s[GIST_MOST - 2]) ? GIST_MOST - 2 : GIST_MOST - 1;
    return s.slice(0, cut).trimEnd() + '…';
  }

  // A swarm's board post longer than this is folded to its gist: a coordinator's brief runs to thousands of characters.
  const POST_FOLD_CHARS = 700, POST_FOLD_LINES = 12;
  function postFolds(text) {
    const s = String(text || '');
    return s.length > POST_FOLD_CHARS || s.split('\n').length > POST_FOLD_LINES;
  }

  // What a member's row says it is doing. Its run was in the agent's process, so once the session has ended none is.
  function swarmWord(member, ended) {
    if (ended || member.state === 'killed') return 'stopped';
    return member.state === 'waiting' ? 'waiting' : 'working';
  }

  function toolBrief(name, input) {
    const i = input || {};
    const pick = (briefIsProse(i) ? i.summary : '') || i.command || i.file_path || i.path || i.pattern || i.description || i.prompt || i.query || i.url || i.skill || '';
    let s = typeof pick === 'string' ? pick : '';
    if (!s && Array.isArray(i.questions) && i.questions[0]) s = String(i.questions[0].question || '');
    if (!s) {
      const first = Object.values(i).find(v => typeof v === 'string' && v);
      s = first || '';
    }
    s = s.replace(/\s+/g, ' ').trim();
    return s.length > 140 ? s.slice(0, 139) + '…' : s;
  }

  // What follows a leading "/" while the message is still that one word; null when the message is not a command being typed.
  function commandQuery(message) {
    const m = /^\/(\S*)$/.exec(message);
    return m ? m[1] : null;
  }

  // The commands whose name holds `query`: the one it names exactly, then those that start with it, then the rest, each in the CLI's order.
  function matchCommands(commands, query) {
    const q = query.toLowerCase();
    const rank = c => { const n = c.name.toLowerCase(); return n === q ? 0 : n.startsWith(q) ? 1 : 2; };
    return commands.filter(c => c.name.toLowerCase().includes(q))
      .map((c, i) => ({ c, i }))
      .sort((a, b) => rank(a.c) - rank(b.c) || a.i - b.i)
      .map(x => x.c);
  }

  // What the pane itself answers to, beside what the CLI offers. On pipes the CLI refuses /resume (its picker is
  // drawn in a terminal), so a host that can move to another conversation gets the command from here.
  const RESUME = { name: 'resume', description: 'Resume a conversation from this folder', hint: '' };
  // Naming the session is the host's to do (revision 5). Typed to an agent it is a prompt like any other: a turn
  // spent on a name. Before revision 5 the text goes on as typed, which the Claude CLI at least takes as its own command.
  const RENAME = { name: 'rename', description: 'Name this session', hint: '<name>' };
  // `bare`: what follows the name is optional, so Enter on it in the menu runs it as it stands (Tab completes it to add more).
  const SKILLS = { name: 'skills', description: 'List skills and commands, or reload them', hint: '[reload]', bare: true };
  // Antigravity's CLI opens a terminal-only board for `/swarm board` (Alt+S); here the pane opens its own live board overlay.
  const SWARM_BOARD = { name: 'swarm board', description: 'Open the live swarm board (Alt+S)', hint: '[--channel <name>]', bare: true };
  // Antigravity's CLI opens a terminal-only MCP manager for `/mcp`; here the pane opens its own MCP manager overlay.
  const MCP = { name: 'mcp', description: 'Manage MCP servers', hint: '[list|enable|disable|add|remove]', bare: true };
  const FORK = { name: 'fork', description: 'Fork this conversation into a new branch', hint: '', bare: true };
  const CD = { name: 'cd', description: 'Change working directory', hint: '<path>', bare: true };
  const BTW = { name: 'btw', description: 'Ask a quick side question without interrupting the turn', hint: '<question>', bare: true };
  function offeredCommands(commands, hostRevision, reload, swarmBoard = false, mcp = false, fork = false, cd = false, btw = false) {
    const extras = (swarmBoard ? [SWARM_BOARD] : []).concat(mcp ? [MCP] : []).concat(fork ? [FORK] : []).concat(cd ? [CD] : []).concat(btw ? [BTW] : []);
    if (hostRevision < 4) return extras.length ? extras.concat(commands.filter(c => !extras.some(o => o.name === c.name))) : commands;
    const own = (hostRevision >= 5 ? [RESUME, RENAME] : [RESUME]).concat(reload ? [SKILLS] : []).concat(extras);
    return own.concat(commands.filter(c => !own.some(o => o.name === c.name)));
  }

  function btwAsked(message) {
    const m = /^\/btw(?:\s+([\s\S]*))?$/i.exec(String(message || '').trim());
    return m ? (m[1] || '').trim() : null;
  }

  function parseShellArgs(text) {
    const out = [];
    const s = String(text || '');
    let cur = '', quote = '', hadToken = false;
    for (let i = 0; i < s.length; i++) {
      const ch = s[i];
      if (quote) {
        if (ch === quote) quote = '';
        else if (ch === '\\' && quote === '"' && i + 1 < s.length && (s[i + 1] === '"' || s[i + 1] === '\\')) cur += s[++i];
        else cur += ch;
      } else if (ch === '"' || ch === "'") {
        quote = ch;
        hadToken = true;
      } else if (/\s/.test(ch)) {
        if (hadToken) { out.push(cur); cur = ''; hadToken = false; }
      } else {
        cur += ch;
        hadToken = true;
      }
    }
    if (hadToken) out.push(cur);
    return out;
  }

  // What `/mcp` asks for: `{ action: 'open' | 'list' | 'toggle' | 'add' | 'remove', ... }`, `{ usage: true }`, or null.
  function mcpAsked(message) {
    const m = /^\/mcp(?:\s+([\s\S]*))?$/i.exec(String(message || '').trim());
    if (!m) return null;
    const rest = (m[1] || '').trim();
    if (!rest) return { action: 'open' };
    const parts = parseShellArgs(rest);
    if (!parts.length) return { action: 'open' };
    const sub = parts[0].toLowerCase();
    if (sub === 'open' && parts.length === 1) return { action: 'open' };
    if ((sub === 'list' || sub === 'ls') && parts.length === 1) return { action: 'list' };
    if ((sub === 'enable' || sub === 'disable') && parts.length === 2)
      return { action: 'toggle', name: parts[1], disabled: sub === 'disable' };
    if ((sub === 'remove' || sub === 'rm' || sub === 'delete') && parts.length === 2)
      return { action: 'remove', name: parts[1] };
    if (sub === 'add') {
      let scope = 'global', idx = 1;
      while (idx < parts.length && parts[idx].startsWith('--')) {
        if (parts[idx] === '--workspace') scope = 'workspace';
        else if (parts[idx] === '--global') scope = 'global';
        else return { usage: true };
        idx++;
      }
      if (parts.length - idx < 2) return { usage: true };
      const name = parts[idx], target = parts[idx + 1], args = parts.slice(idx + 2);
      if (/^https?:\/\//i.test(target)) {
        if (args.length > 0) return { usage: true };
        return { action: 'add', scope, name, transport: 'http', url: target };
      }
      return { action: 'add', scope, name, transport: 'stdio', command: target, args };
    }
    return { usage: true };
  }

  function mcpStatusInfo(server) {
    const st = String(server && server.status || '');
    switch (st) {
      case 'reachable': return { label: 'Reachable', tone: 'ok' };
      case 'authenticated': return { label: 'Signed in', tone: 'ok' };
      case 'needs_auth': return { label: 'Needs auth', tone: 'warn' };
      case 'unreachable': return { label: 'Unreachable', tone: 'bad' };
      case 'error': return { label: 'Error', tone: 'bad' };
      case 'disabled': return { label: 'Disabled', tone: 'muted' };
      case 'shadowed': return { label: 'Shadowed', tone: 'muted' };
      default: return { label: 'Configured', tone: 'info' };
    }
  }

  function mcpSummaryNote(snap) {
    const list = Array.isArray(snap && snap.servers) ? snap.servers : [];
    if (!list.length) return 'No Antigravity MCP servers configured. Run /mcp to add one.';
    const parts = list.map(s => {
      const info = mcpStatusInfo(s);
      const count = Array.isArray(s.tools) && s.tools.length ? `, ${s.tools.length} cached tools` : '';
      return `${s.name} (${s.transport}, ${info.label.toLowerCase()}${count})`;
    });
    return `MCP servers (${list.length}): ${parts.join(' · ')}. Run /mcp to manage.`;
  }

  // What `/swarm board` asks for: `{ channel }` ('' for all channels), `{ usage: true }` for unrecognised arguments, or null.
  function swarmBoardAsked(message) {
    const m = /^\/swarm\s+board(?:\s+([\s\S]*))?$/i.exec(String(message || '').trim());
    if (!m) return null;
    const rest = (m[1] || '').trim();
    if (!rest) return { channel: '' };
    const parts = rest.split(/\s+/);
    if (parts.length === 1) {
      const eq = /^--channel=([A-Za-z0-9_-]+)$/.exec(parts[0]);
      if (eq) return { channel: eq[1] };
      if (/^[A-Za-z0-9_-]+$/.test(parts[0])) return { channel: parts[0] };
      return { usage: true };
    }
    if (parts.length === 2 && (parts[0] === '--channel' || parts[0] === '-c') && /^[A-Za-z0-9_-]+$/.test(parts[1]))
      return { channel: parts[1] };
    return { usage: true };
  }

  function isBoardShortcut(ev) {
    if (!ev || !ev.altKey || ev.ctrlKey || ev.metaKey || ev.shiftKey || ev.isComposing) return false;
    if (typeof ev.getModifierState === 'function' && ev.getModifierState('AltGraph')) return false;
    return String(ev.key || '').toLowerCase() === 's' || ev.code === 'KeyS';
  }

  function isOpenBoardHint(text) {
    return /^Run\s+\/swarm\s+board\s+\(default shortcut alt\+s\)\s+to open the live board\.?$/i.test(String(text || '').trim());
  }

  function filterBoardPosts(posts, filters) {
    const list = Array.isArray(posts) ? posts : [];
    const f = filters || {};
    const channel = String(f.channel || '').trim().toLowerCase();
    const agent = String(f.agent || '').trim().toLowerCase();
    const mention = String(f.mention || '').trim().toLowerCase();
    const query = String(f.query || '').trim().toLowerCase();
    const seqQuery = /^#?(\d+)$/.exec(query);
    return list.filter(p => {
      if (!p) return false;
      if (channel && String(p.channel || 'main').toLowerCase() !== channel) return false;
      if (agent && String(p.agent || '').toLowerCase() !== agent) return false;
      if (mention && !(p.all || (Array.isArray(p.mentions) && p.mentions.some(m => String(m).toLowerCase() === mention)))) return false;
      if (query) {
        if (seqQuery && Number(p.seq) === Number(seqQuery[1])) return true;
        const hay = `${p.agent || ''} #${p.seq} ${p.channel || ''} ${p.text || ''}`.toLowerCase();
        if (!hay.includes(query)) return false;
      }
      return true;
    });
  }

  function sortBoardMembers(members, showKilled) {
    const list = Array.isArray(members) ? members : [];
    const rank = m => m.killed || m.state === 'killed' ? 2 : m.state === 'waiting' ? 1 : 0;
    return list.filter(m => m && (showKilled || !(m.killed || m.state === 'killed')))
      .slice()
      .sort((a, b) => rank(a) - rank(b)
        || (a.role === 'coordinator' ? 0 : 1) - (b.role === 'coordinator' ? 0 : 1)
        || String(a.name || '').localeCompare(String(b.name || ''), undefined, { sensitivity: 'base' }));
  }

  function boardMemberState(member, ended) {
    if (!member) return 'queued';
    if (ended || member.killed || member.state === 'killed') return 'stopped';
    if (member.failed) return member.failKind === 'quota' ? 'quota' : 'failed';
    if (member.done) return 'done';
    return member.state === 'waiting' ? 'waiting' : 'working';
  }

  function boardOverview(snap, ended) {
    const members = Array.isArray(snap && snap.members) ? snap.members : [];
    const byName = new Map(members.map(m => [String(m.name || ''), m]));
    const plan = snap && snap.plan && typeof snap.plan === 'object' ? snap.plan : null;
    const tasksMap = plan && plan.tasks && typeof plan.tasks === 'object' ? plan.tasks : {};
    const threadsIn = plan && Array.isArray(plan.threads) ? plan.threads : [];
    const placed = new Set();
    const threads = threadsIn.map(th => {
      const names = Array.isArray(th.tasks) ? th.tasks : [];
      const rows = names.map(name => {
        placed.add(name);
        const m = byName.get(name) || null;
        return {
          name,
          description: typeof tasksMap[name] === 'string' ? tasksMap[name] : '',
          member: m,
          state: boardMemberState(m, ended),
          activity: m && !ended && !m.killed && m.state === 'working' ? String(m.activity || '') : '',
        };
      });
      const done = rows.filter(r => r.state === 'done').length;
      const working = rows.filter(r => r.state === 'working').length;
      const failed = rows.filter(r => r.state === 'failed' || r.state === 'quota').length;
      return { id: String(th.id || ''), title: String(th.title || ''), goal: String(th.goal || ''), rows, done, total: rows.length, working, failed };
    });

    const workers = members.filter(m => m.role !== 'coordinator' && m.role !== 'narrator' && m.role !== 'monitor');
    const taskNames = Object.keys(tasksMap);
    const tracked = taskNames.length ? taskNames.map(n => byName.get(n) || null) : workers.filter(m => !m.killed || m.done);
    const tasksTotal = tracked.length;
    const tasksDone = tracked.filter(m => m && m.done).length;
    const liveWorkers = workers.filter(m => !m.killed);
    const workingCount = ended ? 0 : liveWorkers.filter(m => m.state === 'working').length;
    const waitingCount = ended ? 0 : liveWorkers.filter(m => m.state === 'waiting').length;
    const failedMembers = ended ? [] : members.filter(m => !m.killed && m.failed);
    const otherMembers = sortBoardMembers(members.filter(m => m.role !== 'coordinator' && !placed.has(m.name)), false);

    return {
      goal: plan && plan.goal ? { title: String(plan.goal.title || ''), line: String(plan.goal.line || '') } : null,
      tasksTotal, tasksDone, workingCount, waitingCount, failedMembers, threads, otherMembers,
    };
  }

  // What `/skills` asks for: 'list' (said alone), 'reload', or 'usage' for anything else said after it; null when the
  // message is not that command. The two forms are the ones the agent's own terminal has.
  function skillsAsked(message) {
    const m = /^\/skills(?:\s+([\s\S]*))?$/.exec(message.trim());
    if (!m) return null;
    const rest = (m[1] || '').trim().toLowerCase();
    return rest === '' || rest === 'list' ? 'list' : rest === 'reload' ? 'reload' : 'usage';
  }

  // The commands and skills an agent offers, as one line. The protocol says a name and a description for each and
  // not which is a skill, so they are not told apart here.
  function skillsNote(agent, commands) {
    const names = commands.map(c => '/' + c.name);
    return names.length ? `${agent} offers ${names.length} commands and skills: ${names.join(', ')}. /skills reload reads them again from disk.`
      : `${agent} has said no commands or skills. /skills reload reads them from disk.`;
  }

  // What reading them again found, as one line. It is the list that is compared: a skill's body is read when the
  // skill is used, so an edit to one is in force either way, and "the same" must not read as "your edit was ignored".
  function reloadNote(msg) {
    const parts = [['Added', msg.added], ['Removed', msg.removed], ['Updated', msg.changed]]
      .filter(([, names]) => Array.isArray(names) && names.length)
      .map(([what, names]) => `${what}: ${names.map(n => '/' + n).join(', ')}.`);
    return parts.length ? 'Skills reloaded. ' + parts.join(' ') : `Skills reloaded: the same ${Number(msg.count) || 0} commands and skills.`;
  }

  // An agent that serves several providers lists each model as "provider/Name" under the id "provider/model"
  // (OpenCode). The provider is a heading in the list, so the choice shows as the model alone.
  function modelLabel(value, name) {
    const id = String(value || ''), text = String(name || id);
    const cut = id.indexOf('/');
    const provider = cut > 0 ? id.slice(0, cut) : '';
    return provider && text.startsWith(provider + '/') && text.length > provider.length + 1
      ? { group: provider, label: text.slice(provider.length + 1) } : { group: '', label: text };
  }

  // The name `/rename …` asks for, on one line ('' when none was typed); null when the message is anything else.
  function renameAsked(message) {
    const m = /^\/rename(?:\s+([\s\S]*))?$/.exec(message.trim());
    return m ? (m[1] || '').replace(/\s+/g, ' ').trim() : null;
  }

  // The conversations whose name holds every word typed, in the order given (newest first).
  function filterSessions(sessions, typed) {
    const words = typed.toLowerCase().split(/\s+/).filter(Boolean);
    if (!words.length) return sessions;
    return sessions.filter(s => { const t = (s.title || '').toLowerCase(); return words.every(w => t.includes(w)); });
  }

  // How long ago, as a person would say it at a glance.
  function ago(at, now) {
    const minutes = Math.max(0, Math.floor((now - at) / 60000));
    if (minutes < 1) return 'just now';
    if (minutes < 60) return `${minutes}m ago`;
    if (minutes < 24 * 60) return `${Math.floor(minutes / 60)}h ago`;
    const days = Math.floor(minutes / (24 * 60));
    if (days < 30) return `${days}d ago`;
    return new Date(at).toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' });
  }

  // Whether a snapshot means "drop what is shown": the scrollback no longer continues from the last byte seen,
  // or the host has moved to another conversation (its epoch changed) and may be answering from that same byte.
  // What Up and Down bring back into the message box, as a terminal's history does: the conversation's earlier
  // messages, then what was sent from here (commands too, which the conversation does not keep), oldest first.
  class Recall {
    constructor() { this.list = []; this.at = -1; this.draft = ''; }
    seed(texts) { this.list = []; for (const t of texts) this.push(t); }
    push(text) {
      const t = String(text || '').trim();
      if (t && this.list[this.list.length - 1] !== t) this.list.push(t);
      this.at = -1;
    }
    // The message before the one shown, or null when there is none; what was being typed is kept for the way back.
    older(current) {
      if (!this.list.length || this.at === 0) return null;
      if (this.at === -1) { this.draft = current; this.at = this.list.length; }
      return this.list[--this.at];
    }
    // The message after the one shown; past the newest, what was being typed. Null when nothing was recalled.
    newer() {
      if (this.at === -1) return null;
      if (++this.at < this.list.length) return this.list[this.at];
      this.at = -1;
      return this.draft;
    }
  }

  function startsOver(seq, epoch, snapshot) {
    return snapshot.start !== seq || (snapshot.epoch || 0) !== epoch;
  }

  // What a line of a unified diff is: added, removed, or neither (context, a hunk header, a file header).
  function diffKind(line) {
    if (line.startsWith('+++') || line.startsWith('---')) return 'same';
    return line.startsWith('+') ? 'add' : line.startsWith('-') ? 'del' : 'same';
  }

  // The width a drag asks for, as one the column can take: no narrower than reads well, no wider than the pane
  // (a pane narrower than that minimum is simply filled).
  function clampWide(px, available) {
    return Math.round(Math.max(WIDE_MIN, Math.min(px, Math.max(WIDE_MIN, available))));
  }

  // The width last chosen, or 0 for the stylesheet's own.
  function storedWide() {
    try { const n = Number(localStorage.getItem(WIDE_KEY)); return n >= WIDE_MIN ? n : 0; } catch { return 0; }
  }

  // Every chat on the page takes the width as it is dragged; it is written down when the drag ends.
  function setWide(px, keep) {
    for (const pane of widePanes) pane(px);
    if (!keep) return;
    try { if (px) localStorage.setItem(WIDE_KEY, String(px)); else localStorage.removeItem(WIDE_KEY); } catch { }
  }

  // Which entry of the model list is the one in force. The session reports the full model id; the list is keyed by
  // alias, and two aliases can name the same model, so the one last picked here wins, then a named alias over "default".
  function modelInForce(models, model, picked) {
    const same = models.filter(m => m.value === model || m.resolved === model);
    return same.find(m => m.value === picked) || same.find(m => m.value === model) || same.find(m => m.value !== 'default') || same[0] || null;
  }

  // Each permission mode with its label, and the one-word label a phone has room for.
  const MODES = [['default', 'Ask permissions', 'Ask'], ['acceptEdits', 'Accept edits', 'Edits'], ['plan', 'Plan mode', 'Plan'], ['bypassPermissions', 'Bypass permissions', 'Bypass']];

  // "Claude Fable 5.2" -> "Fable 5.2", "Default (recommended)" -> "Default".
  function shortModel(name) {
    return name.replace(/^Claude\s+/, '').replace(/\s*\(.*\)\s*$/, '') || name;
  }
  const EFFORTS = ['low', 'medium', 'high', 'xhigh', 'max'];

  // What an edit took out and put in, line by line: [{ op: ' ' | '-' | '+', text }]. Lines the two share stay in
  // place between the changes. Past a size where comparing every pair of lines would stall the page, the old text
  // is shown going and the new coming, which is still true.
  function lineDiff(before, after) {
    const a = String(before).split('\n'), b = String(after).split('\n');
    let head = 0;
    while (head < a.length && head < b.length && a[head] === b[head]) head++;
    let tail = 0;
    while (tail < a.length - head && tail < b.length - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail++;
    const x = a.slice(head, a.length - tail), y = b.slice(head, b.length - tail);
    const middle = [];
    if (x.length * y.length > 400000) {
      for (const t of x) middle.push({ op: '-', text: t });
      for (const t of y) middle.push({ op: '+', text: t });
    } else {
      // Longest common subsequence, filled from the end so the walk forward takes removals before additions.
      const width = y.length + 1;
      const table = new Uint32Array((x.length + 1) * width);
      for (let i = x.length - 1; i >= 0; i--)
        for (let j = y.length - 1; j >= 0; j--)
          table[i * width + j] = x[i] === y[j] ? table[(i + 1) * width + j + 1] + 1 : Math.max(table[(i + 1) * width + j], table[i * width + j + 1]);
      let i = 0, j = 0;
      while (i < x.length && j < y.length) {
        if (x[i] === y[j]) { middle.push({ op: ' ', text: x[i] }); i++; j++; }
        else if (table[(i + 1) * width + j] >= table[i * width + j + 1]) middle.push({ op: '-', text: x[i++] });
        else middle.push({ op: '+', text: y[j++] });
      }
      while (i < x.length) middle.push({ op: '-', text: x[i++] });
      while (j < y.length) middle.push({ op: '+', text: y[j++] });
    }
    const same = t => ({ op: ' ', text: t });
    return a.slice(0, head).map(same).concat(middle, a.slice(a.length - tail).map(same));
  }

  // A run of tool calls in a line: how many, of which tools, and how it stands.
  function runOverview(tools) {
    const counts = new Map();
    for (const t of tools) counts.set(t.name, (counts.get(t.name) || 0) + 1);
    const failed = tools.filter(t => t.result && t.result.error).length;
    const asking = tools.some(asks);
    const running = tools.some(t => taskRunning(t) || (!t.result && !t.stopped && !(t.request && t.request.decision === 'deny')));
    // The call to name while the run is at work: the latest one still going.
    const going = tools.filter(t => taskRunning(t) || (!t.result && !t.stopped)).pop() || tools[tools.length - 1];
    return {
      going,
      words: `${tools.length} tool calls`,
      breakdown: Array.from(counts, ([name, n]) => n > 1 ? `${name} ${n}` : name).join(', '),
      // What its commands are for, where they say: that tells a reader more than the names of the tools.
      about: tools.filter(t => briefIsProse(t.input)).map(t => t.input.summary.replace(/\s+/g, ' ').trim()).join(' · '),
      failed, asking, running,
      state: asking ? 'asking' : running ? 'running' : failed ? 'failed' : 'done',
    };
  }

  // What the CLI offers to remember with an allow, in words: { label, detail }. Null when it offers nothing, or
  // something this cannot describe: a button whose effect is not stated is not offered.
  function alwaysOffer(suggestions) {
    if (!Array.isArray(suggestions) || !suggestions.length) return null;
    const where = { session: 'this session', localSettings: 'in this folder', projectSettings: 'in this project', userSettings: 'everywhere' };
    if (suggestions.every(x => x && x.type === 'setMode' && x.mode === 'acceptEdits' && x.destination === 'session'))
      return { label: 'Allow all edits this session', detail: '' };
    if (suggestions.every(x => x && x.type === 'addRules' && x.behavior === 'allow' && where[x.destination] && Array.isArray(x.rules) && x.rules.length)) {
      const places = Array.from(new Set(suggestions.map(x => where[x.destination])));
      if (places.length !== 1) return null;
      const rules = suggestions.flatMap(x => x.rules).map(r => r.ruleContent ? `${r.toolName}: ${r.ruleContent}` : String(r.toolName));
      return { label: `Always allow ${places[0]}`, detail: rules.join('\n') };
    }
    return null;
  }

  // What the subagent a call started is doing now and how far along it is; '' when it is not at work or has
  // not said. It is its own line under the call, so a narrow screen that cuts the call's line short still shows it.
  function liveStep(tool) {
    const task = tool.task;
    if (taskRunning(tool) && task.last) return task.last + (task.uses > 1 ? `, ${task.uses} tool uses` : '');
    if (!tool.result && !tool.stopped && tool.liveProgress) return tool.liveProgress;
    return '';
  }

  // Whether the task a call started is still at work. One that runs in the foreground is over when its call has
  // its result or was stopped; one sent to the background has its result at once and goes on until it reports.
  function taskRunning(tool) {
    const task = tool.task;
    if (!task || task.status !== 'running' || tool.stopped) return false;
    return task.background || !tool.result;
  }

  // Whether the call, or one a subagent of it made, waits on the person.
  function asks(tool) {
    return !!(tool.request && tool.request.open) || (tool.children || []).some(c => c.kind === 'tool' && asks(c));
  }

  // The text of a plan. The call itself can carry none: the plan then comes with the request for approval, and for
  // a conversation read back from the transcript, where no request is kept, in what the approval said back.
  function planText(tool) {
    const asked = tool.request && tool.request.input && tool.request.input.plan;
    if (typeof asked === 'string' && asked) return asked;
    if (tool.input && typeof tool.input.plan === 'string' && tool.input.plan) return tool.input.plan;
    const said = tool.result && !tool.result.error ? tool.result.text : '';
    const at = said.indexOf('## Approved Plan:');
    return at < 0 ? '' : said.slice(at + '## Approved Plan:'.length).trim();
  }

  // The modes a plan can be approved into: where the session was before it planned, then the two that any session
  // may take. Bypass is offered only as the way back to it, since a session not started with it cannot enter it.
  function planExits(resume) {
    const modes = [];
    for (const m of [resume, 'acceptEdits', 'default']) if (m && m !== 'plan' && !modes.includes(m)) modes.push(m);
    return modes;
  }

  // Math as models write it (LaTeX), found in running text: `$…$`, `\(…\)` in a line, `$$…$$` and `\[…\]` set apart.
  // `before` is the character ahead of `src`. A dollar sign is far more often money or a shell variable than math,
  // so a `$…$` pair counts only when it is shaped like math: it opens after something that is not a letter or a
  // digit and straight onto its first character, closes straight after its last and before something that is not a
  // letter or a digit, and stays on one line ("$5 and $10", "$HOME/$USER" and "US$5" are all left alone).
  // Returns { raw, tex, display } or null. Whether the TeX is any good is for the renderer to say.
  const MATH_START = /\$|\\[(\[]/;
  function mathAt(src, before) {
    let m;
    if ((m = /^\$\$([\s\S]+?)\$\$/.exec(src)) || (m = /^\\\[([\s\S]+?)\\\]/.exec(src)))
      return m[1].trim() && !/\n\s*\n/.test(m[1]) ? { raw: m[0], tex: m[1].trim(), display: true } : null;
    if ((m = /^\\\(([\s\S]+?)\\\)/.exec(src)))
      return m[1].trim() && !/\n\s*\n/.test(m[1]) ? { raw: m[0], tex: m[1].trim(), display: false } : null;
    if (src[0] !== '$' || /[A-Za-z0-9$\\]/.test(before || '') || src.length < 3 || /[\s$]/.test(src[1])) return null;
    let end = 1;
    while ((end = src.indexOf('$', end)) > 0 && src[end - 1] === '\\') end++;
    if (end < 2) return null;
    const tex = src.slice(1, end);
    if (tex.includes('\n') || /\s/.test(tex[tex.length - 1]) || /[A-Za-z0-9]/.test(src[end + 1] || '')) return null;
    return { raw: src.slice(0, end + 1), tex, display: false };
  }

  // What a table cell holds, for how wide its column has to be to be read: 'long' when it has one unbroken thing too
  // long for a narrow column (a path, which may be broken anywhere), 'prose' when it is a sentence, '' when it is short.
  function cellKind(text) {
    const words = String(text).trim().split(/\s+/).filter(Boolean);
    if (words.some(w => w.length > 28)) return 'long';
    return words.join(' ').length > 28 ? 'prose' : '';
  }

  // What the line under a chat at work says once nothing has come for a while.
  function workingText(at, now) { return `Working… last activity ${since(at, now)}, ${timeLabel(at, now, true)}`; }

  // Script assigning '' to a box the keyboard is typing into makes iOS WebKit call into the keyboard, where the app has hung (iOS 26.6): an edit does not.
  // A box that lost the focus in this turn and gets it back afterwards counts as typed into: focus it before, never after.
  function emptyBox(input, doc) {
    if (!input.value) return;
    if (doc.activeElement === input) {
      input.select();
      try { doc.execCommand('delete'); } catch { }
    }
    if (input.value) input.value = '';
  }

  function goalStatusInfo(status) {
    switch (String(status || '')) {
      case 'active': return { label: 'Active', tone: 'ok', canResume: false, canPause: true };
      case 'paused': return { label: 'Paused', tone: 'warn', canResume: true, canPause: false };
      case 'blocked': return { label: 'Blocked', tone: 'bad', canResume: true, canPause: false };
      case 'usageLimited': return { label: 'Usage limited', tone: 'warn', canResume: true, canPause: false };
      case 'budgetLimited': return { label: 'Budget limited', tone: 'warn', canResume: true, canPause: false };
      case 'complete': return { label: 'Complete', tone: 'ok', canResume: false, canPause: false };
      default: return { label: String(status || 'Goal'), tone: 'muted', canResume: false, canPause: false };
    }
  }

  function formatGoalTokens(n) {
    if (!Number.isFinite(n) || n <= 0) return '';
    if (n >= 1e9) return `${(n / 1e9).toFixed(1)}B`;
    if (n >= 1e6) return `${(n / 1e6).toFixed(1)}M`;
    if (n >= 1e3) return `${Math.round(n / 1e3)}k`;
    return String(Math.round(n));
  }

  function formatGoalDuration(seconds) {
    if (!Number.isFinite(seconds) || seconds <= 0) return '';
    const totalMin = Math.floor(seconds / 60);
    if (totalMin < 1) return `${Math.round(seconds)}s`;
    if (totalMin < 60) return `${totalMin}m`;
    const hours = Math.floor(totalMin / 60);
    const mins = totalMin % 60;
    if (hours >= 24 || mins === 0) return `${hours}h`;
    return `${hours}h ${mins}m`;
  }

  function formatGoalMeta(goal) {
    if (!goal) return '';
    const parts = [];
    const used = formatGoalTokens(goal.tokensUsed);
    const budget = formatGoalTokens(goal.tokenBudget);
    if (used && budget) parts.push(`${used} / ${budget} tokens`);
    else if (used) parts.push(`${used} tokens`);
    const dur = formatGoalDuration(goal.timeUsedSeconds);
    if (dur) parts.push(dur);
    return parts.join(' · ');
  }

  function normalizeStepStatus(raw) {
    switch (String(raw || '').toLowerCase()) {
      case 'in_progress':
      case 'inprogress': return 'in_progress';
      case 'done':
      case 'completed': return 'done';
      case 'failed':
      case 'error': return 'failed';
      case 'skipped':
      case 'cancelled':
      case 'canceled': return 'skipped';
      default: return 'pending';
    }
  }

  function normalizeSteps(raw) {
    if (!Array.isArray(raw)) return [];
    const out = [];
    for (const s of raw) {
      if (!s || typeof s !== 'object') continue;
      const title = String(s.title ?? s.content ?? s.step ?? s.subject ?? '').trim();
      if (!title) continue;
      const activeForm = typeof s.activeForm === 'string' ? s.activeForm.trim() : '';
      out.push({ title, activeForm, status: normalizeStepStatus(s.status) });
    }
    return out;
  }

  function stepsSummary(steps, busy) {
    if (!steps || !Array.isArray(steps.items) || !steps.items.length) return null;
    const items = steps.items;
    let done = 0, inProgress = 0, failed = 0, skipped = 0, pending = 0;
    let current = null;
    for (const s of items) {
      if (s.status === 'done') done++;
      else if (s.status === 'in_progress') { inProgress++; if (!current) current = s; }
      else if (s.status === 'failed') failed++;
      else if (s.status === 'skipped') skipped++;
      else pending++;
    }
    const total = items.length;
    const finished = pending === 0 && inProgress === 0;
    const visible = !finished || !!busy || failed > 0;
    const parts = [`${done}/${total} steps`];
    if (failed) parts.push(`${failed} failed`);
    if (skipped) parts.push(`${skipped} skipped`);
    const badge = parts.join(' · ');
    const headline = current
      ? (current.activeForm || current.title)
      : failed > 0 ? (items.find(s => s.status === 'failed')?.title || 'Step failed')
      : finished ? 'All steps complete'
      : (items.find(s => s.status === 'pending')?.title || items[0].title);
    const tone = failed > 0 ? 'bad' : finished ? 'ok' : inProgress > 0 ? 'active' : 'muted';
    return { total, done, inProgress, failed, skipped, pending, finished, visible, badge, headline, tone };
  }

  function stepWindow(items, maxVisible = 7) {
    if (items.length <= maxVisible) return { slice: items, before: 0, after: 0 };
    let anchor = items.findIndex(s => s.status === 'in_progress');
    if (anchor < 0) anchor = items.findIndex(s => s.status === 'failed');
    if (anchor < 0) anchor = items.findIndex(s => s.status === 'pending');
    if (anchor < 0) anchor = items.length - 1;
    let start = Math.max(0, anchor - Math.floor(maxVisible / 2));
    if (start + maxVisible > items.length) start = items.length - maxVisible;
    return { slice: items.slice(start, start + maxVisible), before: start, after: items.length - (start + maxVisible) };
  }

  function diffSummary(diff) {
    if (typeof diff !== 'string' || !diff.trim()) return null;
    let files = 0, added = 0, removed = 0;
    const seen = new Set();
    for (const raw of diff.split('\n')) {
      const line = raw.replace(/\r$/, '');
      if (line.startsWith('diff --git ')) {
        const parts = line.slice(11).split(' ');
        const name = parts[parts.length - 1] || line;
        if (!seen.has(name)) { seen.add(name); files++; }
      } else if (line.startsWith('+++ ') && !seen.size) {
        const name = line.slice(4).trim();
        if (name && name !== '/dev/null' && !seen.has(name)) { seen.add(name); files++; }
      } else if (line.startsWith('+') && !line.startsWith('+++')) {
        added++;
      } else if (line.startsWith('-') && !line.startsWith('---')) {
        removed++;
      }
    }
    if (!files && !added && !removed) return null;
    return { files: Math.max(files, 1), added, removed };
  }

  function formatContextPill(usage) {
    if (!usage || !usage.contextTokens) return null;
    const used = formatGoalTokens(usage.contextTokens);
    if (usage.contextWindow > 0) {
      const pct = Math.min(100, Math.round((usage.contextTokens * 100) / usage.contextWindow));
      const win = formatGoalTokens(usage.contextWindow);
      const tone = pct >= 90 ? 'bad' : pct >= 75 ? 'warn' : 'muted';
      const parts = [`Context: ${pct}% (${used} / ${win})`];
      if (usage.cachedInputTokens > 0) parts.push(`Cached: ${formatGoalTokens(usage.cachedInputTokens)}`);
      if (usage.totalTokens > 0) parts.push(`Session total: ${formatGoalTokens(usage.totalTokens)}`);
      return { text: `${pct}% ctx`, title: parts.join(' · '), tone };
    }
    return { text: `${used} ctx`, title: `Context tokens: ${used}`, tone: 'muted' };
  }

  function formatWindowSpan(mins) {
    if (!Number.isFinite(mins) || mins <= 0) return '';
    if (mins >= 1440 && mins % 1440 === 0) return `${mins / 1440}d`;
    if (mins >= 60 && mins % 60 === 0) return `${mins / 60}h`;
    return `${mins}m`;
  }

  function formatRateLimitsPill(rl) {
    if (!rl) return null;
    const windows = [];
    for (const w of [rl.primary, rl.secondary]) {
      if (!w || typeof w.usedPercent !== 'number') continue;
      const pct = Math.max(0, Math.min(100, Math.round(w.usedPercent)));
      const span = formatWindowSpan(w.windowDurationMins) || (windows.length === 0 ? '5h' : '7d');
      windows.push({ pct, span, resetsAt: w.resetsAt || 0 });
    }
    if (!windows.length) return null;
    const top = windows.reduce((best, w) => w.pct > best.pct ? w : best, windows[0]);
    const tone = top.pct >= 90 ? 'bad' : top.pct >= 75 ? 'warn' : 'muted';
    const title = windows.map(w => {
      const reset = w.resetsAt > 0 ? ` (resets ${new Date(w.resetsAt * 1000).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' })})` : '';
      return `${w.span}: ${w.pct}% used${reset}`;
    }).join(' · ');
    return { text: `${top.span} ${top.pct}%`, title: (rl.limitName ? rl.limitName + ' — ' : '') + title, tone };
  }

  const api = { HOST_REPLAYS, emptyBox, briefIsProse, thoughtGist, postFolds, swarmWord, swarmBoardAsked, isBoardShortcut, isOpenBoardHint, filterBoardPosts, sortBoardMembers, boardMemberState, boardOverview, parseShellArgs, mcpAsked, mcpStatusInfo, mcpSummaryNote, goalStatusInfo, formatGoalMeta, normalizeStepStatus, normalizeSteps, stepsSummary, stepWindow, diffSummary, formatContextPill, formatRateLimitsPill, btwAsked, workingText, cellKind, mathAt, ChatModel, timeLabel, since, pauseBefore, PAUSE_MS, LineReader, Wire, toolBrief, textOf, commandQuery, matchCommands, modelInForce, shortModel, lineDiff, runOverview, alwaysOffer, planExits, planText, liveStep, taskRunning, asks, offeredCommands, renameAsked, skillsAsked, skillsNote, reloadNote, modelLabel, Recall, filterSessions, ago, startsOver, clampWide, diffKind };
  if (typeof module !== 'undefined' && module.exports) { module.exports = api; return; }

  // ================= the page side =================

  const SAFE_TAGS = new Set(['P', 'BR', 'HR', 'EM', 'STRONG', 'DEL', 'CODE', 'PRE', 'BLOCKQUOTE', 'UL', 'OL', 'LI', 'A', 'H1', 'H2', 'H3', 'H4', 'H5', 'H6',
    'TABLE', 'THEAD', 'TBODY', 'TR', 'TH', 'TD', 'INPUT', 'SPAN', 'DIV']);

  function escapeHtml(s) {
    return String(s).replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  }

  // ---- math ----
  // The markdown pass only marks where math is (two private-use characters around its number), so that what it
  // makes still goes through the scrub as plain text; the formulas are drawn into those places afterwards.
  const MATH_OPEN = '\uE000', MATH_CLOSE = '\uE001';
  let maths = [];
  function mathMark(token) { maths.push(token); return MATH_OPEN + (maths.length - 1) + MATH_CLOSE; }

  // What KaTeX is let put on the page: its own spans and the drawings inside them (a root sign, a stretched brace).
  const MATH_TAGS = new Set(['span', 'svg', 'path', 'line']);
  const MATH_ATTRS = new Set(['class', 'style', 'aria-hidden', 'xmlns', 'width', 'height', 'viewbox', 'preserveaspectratio', 'd', 'x1', 'y1', 'x2', 'y2', 'stroke-width']);

  // The formula as an element, or null when it is not TeX that can be drawn (the text then stays as it was typed).
  // Never MathML: the first <math> in a page makes Chromium load its own stylesheet for it, whose `:nth-child` rules
  // are tried on every element, and from then on a part added to any conversation has the whole of it styled again
  // (17 ms where it took under one, for good; AGENTS.md). KaTeX draws with spans and its fonts (katex.css).
  // The deck page has katex.css in its head (it is in the app, so it costs nothing). A phone fetches the page afresh
  // each time it opens a chat, and the fonts are 266 KB even compressed: there it is asked for when the first formula
  // is drawn, and formulas are kept out of sight until it has come (without it they are a jumble of letters).
  let mathStyled = false;
  function mathStyles() {
    if (mathStyled) return;
    mathStyled = true;
    if (document.querySelector('link[href$="katex.css"]')) return;
    const link = document.createElement('link');
    link.rel = 'stylesheet';
    link.href = 'katex.css';
    document.documentElement.classList.add('math-loading');
    const come = () => document.documentElement.classList.remove('math-loading');
    link.addEventListener('load', come);
    link.addEventListener('error', come);
    document.head.appendChild(link);
  }

  function mathNode(m) {
    if (!root.katex) return null;
    mathStyles();
    try {
      const tpl = document.createElement('template');
      tpl.innerHTML = root.katex.renderToString(m.tex, { output: 'html', displayMode: !!m.display, throwOnError: true, trust: false, strict: 'ignore', maxExpand: 500 });
      const math = tpl.content.firstElementChild;
      if (!math || tpl.content.childElementCount !== 1 || !/^katex/.test(math.className)) return null;
      for (const el of [math, ...math.querySelectorAll('*')]) {
        if (!MATH_TAGS.has(el.localName)) return null;
        for (const attr of Array.from(el.attributes)) {
          if (!MATH_ATTRS.has(attr.name.toLowerCase())) el.removeAttribute(attr.name);
          else if (attr.name === 'style' && /url\(|expression|@import|javascript:/i.test(attr.value)) return null;
        }
      }
      math.dataset.tex = m.tex;
      return math;
    } catch { return null; }
  }

  function placeMath(node, found) {
    const walker = document.createTreeWalker(node, NodeFilter.SHOW_TEXT);
    const marked = [];
    for (let t; (t = walker.nextNode());) if (t.data.includes(MATH_OPEN)) marked.push(t);
    for (const t of marked) {
      const parts = t.data.split(new RegExp(MATH_OPEN + '(\\d+)' + MATH_CLOSE));
      const made = document.createDocumentFragment();
      parts.forEach((part, i) => {
        if (i % 2 === 0) { if (part) made.appendChild(document.createTextNode(part)); return; }
        const m = found[Number(part)];
        if (!m) return;
        const drawn = mathNode(m);
        if (!drawn) { made.appendChild(document.createTextNode(m.raw.replace(/\s+$/, ''))); return; }
        // A full stop or comma straight after a formula stays on its line: left to itself the browser will put it
        // alone on the next one.
        const closing = /^[.,;:!?)\]}%’”]{1,3}/.exec(parts[i + 1] || '');
        if (!closing || m.display) { made.appendChild(drawn); return; }
        const glued = document.createElement('span');
        glued.className = 'math-glue';
        glued.append(drawn, document.createTextNode(closing[0]));
        parts[i + 1] = parts[i + 1].slice(closing[0].length);
        made.appendChild(glued);
      });
      t.replaceWith(made);
    }
  }

  let markedReady = false;
  // `files`: links to files on the session's computer are kept as links (the deck opens them; a phone cannot).
  function markdown(text, files) {
    if (!root.marked) return '<p>' + escapeHtml(text).replace(/\n/g, '<br>') + '</p>';
    if (!markedReady) {
      markedReady = true;
      root.marked.use({
        gfm: true,
        breaks: true,
        renderer: {
          // The model's text is not trusted to carry markup: what it writes as HTML is shown as the text it is.
          html(token) { return escapeHtml(token.text || token.raw || ''); },
          image(token) { return escapeHtml(token.text || token.href || ''); },
        },
        // Math is taken out before the markdown rules see it: `_`, `*` and `\\` mean other things inside a formula.
        // Code is tokenized first where it starts first, so a `$` in a code span or block is never math.
        extensions: [
          {
            name: 'mathBlock', level: 'block',
            start(src) { const m = /(^|\n)(\$\$|\\\[)/.exec(src); return m ? m.index + m[1].length : undefined; },
            tokenizer(src) {
              const m = mathAt(src, '');
              const tail = m && m.display ? /^[ \t]*(\n|$)/.exec(src.slice(m.raw.length)) : null;
              if (tail) return { type: 'mathBlock', raw: m.raw + tail[0], tex: m.tex, display: true };
            },
            renderer(token) { return '<p>' + mathMark(token) + '</p>\n'; },
          },
          {
            name: 'math', level: 'inline',
            start(src) { const i = src.search(MATH_START); return i < 0 ? undefined : i; },
            tokenizer(src, tokens) {
              const last = tokens && tokens.length ? tokens[tokens.length - 1] : null;
              const m = mathAt(src, last && typeof last.raw === 'string' ? last.raw.slice(-1) : '');
              if (m) return { type: 'math', raw: m.raw, tex: m.tex, display: m.display };
            },
            renderer(token) { return mathMark(token); },
          },
        ],
      });
    }
    let html;
    maths = [];
    try { html = root.marked.parse(text.replace(/[\uE000\uE001]/g, '')); } catch { return '<p>' + escapeHtml(text) + '</p>'; }
    const tpl = document.createElement('template');
    tpl.innerHTML = html;
    scrub(tpl.content, !!files);
    if (maths.length) placeMath(tpl.content, maths);
    maths = [];
    for (const cell of tpl.content.querySelectorAll('td, th')) {
      const kind = cellKind(cell.textContent || '');
      if (kind) cell.className = kind;
    }
    return tpl.innerHTML;
  }

  // Whatever the markdown pass produced, only plain formatting survives it: no scripts, handlers, styles or remote loads.
  // A link to a file on the computer the session runs on (`file:///C:/…` or `C:/…`), which the deck can open there.
  const FILE_LINK = /^(file:\/\/\/[A-Za-z]:|[A-Za-z]:[\\/])/i;

  function scrub(node, files) {
    for (const el of Array.from(node.querySelectorAll('*'))) {
      if (!SAFE_TAGS.has(el.tagName)) { el.replaceWith(document.createTextNode(el.textContent || '')); continue; }
      for (const attr of Array.from(el.attributes)) {
        const name = attr.name.toLowerCase();
        if (el.tagName === 'A' && name === 'href' && (/^(https?:|mailto:)/i.test(attr.value.trim()) || (files && FILE_LINK.test(attr.value.trim())))) continue;
        if (el.tagName === 'CODE' && name === 'class' && /^language-[\w+#.-]+$/.test(attr.value)) continue;
        if ((el.tagName === 'TH' || el.tagName === 'TD') && name === 'align' && /^(left|right|center)$/.test(attr.value)) continue;
        if (el.tagName === 'INPUT' && (name === 'type' && attr.value === 'checkbox' || name === 'checked' || name === 'disabled')) continue;
        el.removeAttribute(attr.name);
      }
      if (el.tagName === 'INPUT' && el.getAttribute('type') !== 'checkbox') el.remove();
      if (el.tagName === 'INPUT') el.setAttribute('disabled', '');
    }
  }

  function h(tag, cls, text) {
    const el = document.createElement(tag);
    if (cls) el.className = cls;
    if (text !== undefined) el.textContent = text;
    return el;
  }

  function clip(s, max) {
    s = String(s);
    return s.length > max ? s.slice(0, max) + `\n… ${s.length - max} more characters` : s;
  }

  function create(opts) {
    const { el, id, port, token, post } = opts;
    const now = opts.now || (() => Date.now());
    const model = new ChatModel(now);
    const nodes = new Map();
    let ws = null, seq = 0, reader = new LineReader(false), closed = false, disposed = false, retries = 0, connected = false, frame = 0;
    // The deck times this pane's long work for its performance log; anywhere else it just runs.
    const timed = opts.timed || ((_what, _id, fn) => fn());
    // Earlier conversation: whether this host pages it, whether a page was already put in, and the request out now.
    let hostPages = false, paged = false, asked = '', nextAsk = 1, draftKey = '';
    // The host's conversation counter and what it can do; the list of conversations while one is being picked;
    // and the conversation asked for until the host has moved to it or said it will not.
    let epoch = 0, hostRevision = 0, choosing = null, resuming = '', sessionId = String(opts.session || '');

    el.classList.add('chat');
    const scroll = h('div', 'chat-scroll');
    const column = h('div', 'chat-column');
    const empty = h('div', 'chat-empty', 'Type a message to start.');
    const working = h('div', 'working', 'Working…');
    working.hidden = true;
    const earlier = h('button', 'load-earlier', 'Load earlier messages');
    earlier.type = 'button';
    earlier.hidden = true;
    // When the conversation was last heard from, under its last message: someone coming back to it reads that
    // without scrolling. Shown once it has been quiet for a minute and nothing is running.
    const tail = h('div', 'time-tail');
    tail.hidden = true;
    // A session started before an update keeps running on the host it was started with.
    const behind = h('div', 'host-behind', 'This chat started before the last Session Deck update. Until it restarts, a reply can show on one screen and be missing on the other. To restart it now, right-click it in the desktop\'s session list. A restart ends any timer or subagent it still has running.');
    behind.hidden = true;
    column.append(earlier, empty, working, tail, behind);
    scroll.appendChild(column);

    // The composer is one card: what is attached, the message, and under it the session's settings and the send button.
    const compose = h('div', 'chat-compose');
    const btwBar = h('div', 'btw-bar');
    btwBar.hidden = true;
    const tasksBar = h('div', 'tasks-bar');
    tasksBar.hidden = true;
    const diffBar = h('div', 'diff-bar');
    diffBar.hidden = true;
    const stepsBar = h('div', 'steps-bar');
    stepsBar.hidden = true;
    const goalBar = h('div', 'goal-bar');
    goalBar.hidden = true;
    const card = h('div', 'composer');
    const menu = h('div', 'slash-menu');
    menu.setAttribute('role', 'listbox');
    menu.setAttribute('aria-label', 'Commands');
    menu.hidden = true;
    const shelf = h('div', 'attachments');
    shelf.hidden = true;
    const input = document.createElement('textarea');
    input.rows = 1;
    input.placeholder = 'Message Claude';
    input.spellcheck = false;
    const row = h('div', 'composer-row');
    const pick = label => { const s = document.createElement('select'); s.className = 'pick'; s.title = label; s.setAttribute('aria-label', label); s.hidden = true; return s; };
    const modelPick = pick('Model'), effortPick = pick('Effort'), modePick = pick('Permission mode');
    const diffPill = h('button', 'meta-pill diff-pill');
    diffPill.type = 'button';
    diffPill.hidden = true;
    const queuePill = h('span', 'meta-pill warn');
    queuePill.hidden = true;
    const bgBtn = h('button', 'meta-pill');
    bgBtn.type = 'button';
    bgBtn.textContent = 'Background';
    bgBtn.title = 'Send running foreground command/agent to the background';
    bgBtn.hidden = true;
    const metaStrip = h('div', 'composer-meta');
    metaStrip.hidden = true;
    metaStrip.append(diffPill, queuePill, bgBtn);
    const stateText = h('span', 'composer-state');
    const action = h('button', 'chat-send');
    action.type = 'button';
    // Pasting is how an image gets in on a desktop; a phone has no such gesture worth relying on, so there is a button too.
    const picker = document.createElement('input');
    picker.type = 'file';
    picker.accept = 'image/png,image/jpeg,image/gif,image/webp,application/pdf,.pdf';
    picker.multiple = true;
    picker.hidden = true;
    const addImage = h('button', 'chat-attach');
    addImage.type = 'button';
    addImage.setAttribute('aria-label', 'Attach image or PDF');
    addImage.title = 'Attach image or PDF';
    addImage.innerHTML = '<svg viewBox="0 0 16 16" width="16" height="16" aria-hidden="true"><path d="M8 3v10M3 8h10" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg>';
    addImage.hidden = true;
    row.append(addImage, picker, modelPick, effortPick, modePick, metaStrip, stateText, action);
    card.append(menu, shelf, input, row);
    // Back to the latest message, for a reader who has scrolled up; it carries a dot once something new has come below.
    const toLatest = h('button', 'chat-to-latest');
    toLatest.type = 'button';
    toLatest.title = 'Jump to the latest message';
    toLatest.setAttribute('aria-label', 'Jump to the latest message');
    toLatest.innerHTML = '<svg viewBox="0 0 16 16" width="16" height="16" aria-hidden="true"><path d="M8 3v10M3.5 8.5 8 13l4.5-4.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/></svg>';
    toLatest.hidden = true;
    compose.append(toLatest, btwBar, tasksBar, diffBar, stepsBar, goalBar, card);
    el.append(scroll, compose);

    const ARROW = '<svg viewBox="0 0 16 16" width="16" height="16" aria-hidden="true"><path d="M8 13V3.5M3.5 8 8 3.5 12.5 8" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/></svg>';
    const SQUARE = '<svg viewBox="0 0 16 16" width="16" height="16" aria-hidden="true"><rect x="4" y="4" width="8" height="8" rx="1.5" fill="currentColor"/></svg>';
    let shots = [], nextShot = 1, preparing = false, hostTakesImages = false, pickedModel = '', drawnCatalog = null, menuItems = [], menuActive = 0, menuClosedFor = null, goalExpanded = false, goalBusy = false, goalClearArmed = false, goalClearTimer = 0, stepsExpanded = !opts.touch, stepsDismissedRev = -1, diffExpanded = false, armedRewind = null, armedRewindTimer = 0, btwPending = '', btwEntries = [];
    const rewindWaiters = new Map();
    diffPill.addEventListener('click', () => { diffExpanded = !diffExpanded; paintMeta(); });
    bgBtn.addEventListener('click', () => sendTaskAction('background', ''));

    function sendBtw(question) {
      if (!ws || ws.readyState !== WebSocket.OPEN) return;
      btwPending = question;
      const history = btwEntries.filter(e => e.response && !e.error).slice(-6).map(e => ({ question: e.question, response: e.response }));
      ws.send(JSON.stringify({ type: 'btw', request: 'btw' + nextAsk++, question, history }));
      paintBtw();
    }

    function gotBtwAnswer(msg) {
      btwPending = '';
      btwEntries.push({
        question: String(msg.question || ''),
        response: msg.ok ? String(msg.response || '') : '',
        error: msg.ok ? '' : String(msg.error || 'Side question failed.'),
      });
      if (btwEntries.length > 6) btwEntries.shift();
      paintBtw();
    }

    function paintBtw() {
      btwBar.textContent = '';
      if (!btwPending && !btwEntries.length) {
        btwBar.hidden = true;
        return;
      }
      btwBar.hidden = false;
      const head = h('div', 'diff-bar-head');
      head.append(h('span', 'steps-badge active', '/btw'), h('span', 'diff-bar-title', btwPending ? 'Thinking on the side…' : 'Side question (not saved to chat)'));
      const close = h('button', 'steps-dismiss', '×');
      close.type = 'button';
      close.title = 'Dismiss side answers';
      close.setAttribute('aria-label', 'Dismiss side answers');
      close.addEventListener('click', () => { btwPending = ''; btwEntries = []; paintBtw(); });
      head.appendChild(close);
      btwBar.appendChild(head);
      const list = h('div', 'btw-list');
      for (const entry of btwEntries) {
        const qa = h('div', 'btw-entry');
        qa.appendChild(h('div', 'btw-q', entry.question));
        if (entry.error) {
          qa.appendChild(h('div', 'btw-err', entry.error));
        } else {
          const ans = h('div', 'md btw-a');
          ans.innerHTML = markdown(entry.response, !opts.touch);
          decorate(ans, true);
          qa.appendChild(ans);
        }
        list.appendChild(qa);
      }
      if (btwPending) {
        const qa = h('div', 'btw-entry');
        qa.append(h('div', 'btw-q', btwPending), h('div', 'btw-wait', 'Answering…'));
        list.appendChild(qa);
      }
      btwBar.appendChild(list);
    }

    function sendTaskAction(actionName, taskId) {
      if (!ws || ws.readyState !== WebSocket.OPEN) return;
      ws.send(JSON.stringify({ type: 'task_action', request: 'ta' + nextAsk++, action: actionName, taskId: taskId || '' }));
    }

    function sendSetCwd(path) {
      if (!ws || ws.readyState !== WebSocket.OPEN) return;
      ws.send(JSON.stringify({ type: 'set_cwd', request: 'cd' + nextAsk++, path }));
    }

    function gotTaskResult(msg) {
      if (!msg.ok) {
        model.add({ kind: 'note', tone: 'error', text: String(msg.error || 'Task action failed.') });
        return;
      }
      if (msg.action === 'output') {
        const text = String(msg.output || '').trim();
        model.add({ kind: 'note', tone: 'plain', text: text ? `Task ${msg.taskId} output:\n${clip(text, 2000)}` : `Task ${msg.taskId} has no output yet.` });
      } else if (msg.action === 'stop') {
        model.add({ kind: 'note', tone: 'plain', text: `Stopped task ${msg.taskId}` });
      } else if (msg.action === 'background') {
        model.add({ kind: 'note', tone: 'plain', text: 'Sent running task to the background' });
      }
    }

    function gotCwdChanged(msg) {
      model.add(msg.ok
        ? { kind: 'note', tone: 'plain', text: `Working directory: ${msg.cwd}` }
        : { kind: 'note', tone: 'error', text: String(msg.error || 'Could not change directory.') });
    }

    function clearArmedRewind() {
      if (armedRewindTimer) { clearTimeout(armedRewindTimer); armedRewindTimer = 0; }
      if (armedRewind) { const prev = armedRewind.item; armedRewind = null; model.touch(prev); schedule(); }
    }

    function sendFork(item) {
      if (!ws || ws.readyState !== WebSocket.OPEN) return;
      const request = 'f' + nextAsk++;
      ws.send(JSON.stringify({ type: 'fork', request, messageId: item && item.uuid ? item.uuid : '', turnId: item && item.turnId ? item.turnId : '' }));
      model.add({ kind: 'note', tone: 'plain', text: 'Forking conversation…' });
      schedule();
    }

    function requestRewind(item, dryRun) {
      if (!ws || ws.readyState !== WebSocket.OPEN) return;
      const request = 'rw' + nextAsk++;
      rewindWaiters.set(request, { item, dryRun });
      ws.send(JSON.stringify({ type: 'rewind', request, messageId: item.uuid || '', turnId: item.turnId || '', dryRun: !!dryRun }));
    }

    function gotForked(msg) {
      model.add(msg.ok
        ? { kind: 'note', tone: 'plain', text: 'Forked conversation' + (msg.session ? ` (${msg.session.slice(0, 8)}…)` : '') }
        : { kind: 'note', tone: 'error', text: String(msg.error || 'Could not fork conversation.') });
    }

    function gotRewound(msg) {
      const waiter = rewindWaiters.get(msg.request);
      if (waiter) rewindWaiters.delete(msg.request);
      if (!msg.ok) {
        clearArmedRewind();
        model.add({ kind: 'note', tone: 'error', text: String(msg.error || 'Could not rewind.') });
        return;
      }
      if (msg.dryRun && waiter) {
        const files = Array.isArray(msg.filesChanged) ? msg.filesChanged.length : 0;
        const label = files > 0
          ? `Confirm rewind (${files} ${files === 1 ? 'file' : 'files'}${msg.insertions || msg.deletions ? `, +${msg.insertions || 0} -${msg.deletions || 0}` : ''})`
          : 'Confirm rewind';
        clearArmedRewind();
        armedRewind = { item: waiter.item, label };
        armedRewindTimer = setTimeout(clearArmedRewind, 8000);
        model.touch(waiter.item);
        return;
      }
      clearArmedRewind();
      const files = Array.isArray(msg.filesChanged) ? msg.filesChanged.length : 0;
      model.add({ kind: 'note', tone: 'plain', text: files > 0 ? `Rewound ${files} ${files === 1 ? 'file' : 'files'}` : 'Rewound conversation' });
    }

    const sendLine = line => { if (ws && ws.readyState === WebSocket.OPEN) { ws.send(JSON.stringify({ type: 'input', data: line + '\n' })); return true; } return false; };

    // Every place the page itself puts words in the message box, or takes them out, goes through here.
    let emptying = false;
    function setBox(text) {
      if (text || !opts.touch) { input.value = text; return; }
      emptying = true;
      try { emptyBox(input, document); } finally { emptying = false; }
    }

    function nearBottom() { return scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 60; }

    // On a phone a tap on the conversation puts the keyboard away, as it does in any chat: the app shows no
    // bar over the keyboard to do it with. A tap on something that answers to taps is left to it.
    if (opts.touch) scroll.addEventListener('click', ev => {
      if (ev.target.closest('a, button, summary, select, input, textarea, label')) return;
      if (String(getSelection() || '')) return;
      if (document.activeElement === input) input.blur();
    });
    // On a desktop a click anywhere in the chat that is not on a control, and not the end of selecting text,
    // puts the cursor in the message box, so what is typed next goes there.
    if (!opts.touch) el.addEventListener('click', ev => {
      if (ev.target.closest('a, button, summary, select, input, textarea, label, .slash-menu, .chat-grip, .swarm-board, .mcp-panel')) return;
      if (String(getSelection() || '')) return;
      if (!input.disabled) input.focus({ preventScroll: true });
    });

    // A keyboard coming up (or a window made shorter) shrinks the conversation under a reader who was at the
    // latest message: they stay there, rather than being left looking at whatever is now at the top.
    let atLatest = true, heightSeen = scroll.clientHeight;
    // A scroll reported while the area is changing height (a phone's keyboard coming up) is the browser's doing,
    // not the reader's: it must not be read as their having left the latest message, or they are left behind.
    scroll.addEventListener('scroll', () => {
      const below = scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight;
      if (scroll.clientHeight === heightSeen) atLatest = below < 60;
      showToLatest(below > TO_LATEST_FROM);
    }, { passive: true });
    // A few lines up is still reading the latest; the button shows from about this far.
    const TO_LATEST_FROM = 240;
    let newBelow = false;
    function showToLatest(show) {
      if (!show) newBelow = false;
      if (toLatest.hidden === show) toLatest.hidden = !show;
      if (toLatest.classList.contains('news') !== (show && newBelow)) toLatest.classList.toggle('news', show && newBelow);
    }
    toLatest.addEventListener('click', () => {
      atLatest = true;
      scroll.scrollTop = scroll.scrollHeight;
      showToLatest(false);
      if (!opts.touch && !input.disabled) input.focus({ preventScroll: true });
    });
    // A table too wide for the pane scrolls sideways (chat.css). The edge it is cut at fades, so it reads as going on
    // and not as all there is. Every table is read before any is written to, so it is one layout however many there are.
    function edges(tables) {
      const seen = [];
      for (const t of tables) seen.push([t, t.scrollWidth - t.clientWidth - t.scrollLeft > 1, t.scrollLeft > 1]);
      for (const [t, more, back] of seen) { t.classList.toggle('more', more); t.classList.toggle('back', back); }
    }
    let widthSeen = -1;
    const resized = new ResizeObserver(() => {
      heightSeen = scroll.clientHeight;
      if (atLatest) scroll.scrollTop = scroll.scrollHeight;
      placeGrips();
      // Width only: it is what decides whether a table fits (and a pane that was hidden has none until it is shown).
      if (scroll.clientWidth !== widthSeen) { widthSeen = scroll.clientWidth; edges(column.querySelectorAll('.md table')); }
    });
    resized.observe(scroll);
    column.addEventListener('scroll', e => { if (e.target instanceof Element && e.target.tagName === 'TABLE') edges([e.target]); }, { capture: true, passive: true });

    // ---- the column's width ----

    // A thin line at each edge of the column, shown while the pointer is over the pane. Dragging either moves both,
    // since the column stays centred; a double click goes back to the stylesheet's width. A phone has no edges to drag.
    const grips = opts.touch ? [] : ['left', 'right'].map(side => {
      const grip = h('div', 'chat-grip ' + side);
      grip.title = 'Drag to change the width of the conversation. Double-click to reset.';
      el.appendChild(grip);
      return grip;
    });

    function placeGrips() {
      if (!grips.length) return;
      // Kept a little inside the scrolling area: a column as wide as its pane would otherwise put them under the
      // scrollbar and the edge of the next pane, where they cannot be taken hold of.
      const pane = el.getBoundingClientRect(), col = column.getBoundingClientRect(), area = scroll.getBoundingClientRect();
      const least = area.left - pane.left + GRIP_INSET, most = area.left - pane.left + scroll.clientWidth - GRIP_INSET;
      grips[0].style.left = Math.max(least, col.left - pane.left) + 'px';
      grips[1].style.left = Math.min(most, col.right - pane.left) + 'px';
    }

    function applyWide(px) {
      if (px) el.style.setProperty('--chat-wide', px + 'px'); else el.style.removeProperty('--chat-wide');
      // A width someone chose is the width they want to read at: the stylesheet's own limit on a line's length steps aside.
      el.classList.toggle('widened', !!px);
      placeGrips();
      if (atLatest) scroll.scrollTop = scroll.scrollHeight;
    }

    for (const grip of grips) {
      grip.addEventListener('pointerdown', ev => {
        if (ev.button !== 0) return;
        ev.preventDefault();
        grip.setPointerCapture(ev.pointerId);
        el.classList.add('sizing');
        // The column is centred in the scrolling area, so its width is twice the pointer's distance from that centre.
        const centre = scroll.getBoundingClientRect().left + scroll.clientWidth / 2;
        let wide = 0;
        const move = e => { wide = clampWide(2 * Math.abs(e.clientX - centre), scroll.clientWidth); setWide(wide, false); };
        const end = () => {
          grip.removeEventListener('pointermove', move);
          grip.removeEventListener('pointerup', end);
          grip.removeEventListener('pointercancel', end);
          el.classList.remove('sizing');
          if (wide) setWide(wide, true);
        };
        grip.addEventListener('pointermove', move);
        grip.addEventListener('pointerup', end);
        grip.addEventListener('pointercancel', end);
      });
      grip.addEventListener('dblclick', () => setWide(0, true));
    }
    if (grips.length) {
      widePanes.add(applyWide);
      applyWide(storedWide());
    }

    // Every pane shares one thread, so a chat behind another tab is drawn at most this often: drawn each frame, it
    // holds up the pane being typed in. It is drawn at once when it is come back to.
    const BEHIND_MS = 2000;
    const away = opts.behind || (() => false);
    let later = 0;
    function draw() {
      if (!frame) frame = requestAnimationFrame(() => { frame = 0; timed('chat-paint', id, paint); });
    }
    function schedule() {
      if (frame || later) return;
      if (away()) later = setTimeout(() => { later = 0; draw(); }, BEHIND_MS);
      else draw();
    }
    // Drawn behind another tab, a pane measures nothing (see paint): what that left undone is done when it is shown.
    let unsettled = false;
    const shownAgain = opts.behind ? new MutationObserver(() => {
      if (away()) return;
      if (boardOpen) pollBoardNow();
      if (!(later || unsettled)) return;
      if (later) { clearTimeout(later); later = 0; }
      draw();
    }) : null;
    if (shownAgain) shownAgain.observe(el, { attributes: true, attributeFilter: ['class'] });

    // A foldable part right under another sits close to it. The stylesheet could say so itself (`details + details`),
    // but then the engine styles every foldable part of the conversation again whenever one is added (chat.css).
    function tighten(part) {
      const before = part.previousElementSibling;
      const tight = part.localName === 'details' && !!before && before.localName === 'details';
      if (part.classList.contains('tight') !== tight) part.classList.toggle('tight', tight);
    }

    function paint() {
      // Asking where anything is makes the browser lay the whole page out there and then, every tab of it. A pane
      // nobody can see asks nothing: whether its reader was at the latest message is remembered, not measured.
      const hidden = away();
      const stick = hidden || unsettled ? atLatest : nearBottom();
      if (model.cleared) {
        model.cleared = false;
        for (const n of nodes.values()) n.remove();
        nodes.clear();
      }
      const drawn = [], placed = [];
      for (const item of model.dirty) {
        let node = nodes.get(item);
        if (item.removed) { if (node) { placed.push(node.nextElementSibling); node.remove(); nodes.delete(item); } continue; }
        const fresh = render(item, node);
        drawn.push(fresh);
        if (!node) {
          nodes.set(item, fresh);
          // Ahead of the next item that is on the page: a page of earlier conversation arrives as many at once.
          let before = working;
          for (let i = model.items.indexOf(item) + 1; i < model.items.length; i++) {
            const n = nodes.get(model.items[i]);
            if (n && n.parentNode === column) { before = n; break; }
          }
          column.insertBefore(fresh, before);
          placed.push(fresh, fresh.nextElementSibling);
        } else if (fresh !== node) {
          node.replaceWith(fresh);
          nodes.set(item, fresh);
          placed.push(fresh, fresh.nextElementSibling);
        }
      }
      model.dirty.clear();
      for (const n of placed) if (n && n.parentNode === column) tighten(n);
      const tables = hidden ? [] : unsettled ? Array.from(column.querySelectorAll('.md table'))
        : drawn.flatMap(n => n.isConnected && n.querySelectorAll ? Array.from(n.querySelectorAll('.md table')) : []);
      if (tables.length) edges(tables);
      empty.style.display = model.items.length ? 'none' : '';
      earlier.hidden = !(hostPages && model.earlier && model.historyAsk());
      earlier.disabled = !!asked || !connected;
      earlier.textContent = asked ? 'Loading…' : 'Load earlier messages';
      paintStatus();
      paintTail();
      unsettled = hidden;
      if (stick && !hidden) scroll.scrollTop = scroll.scrollHeight;
      // Something came while the reader was further up: the button says so, without anyone measuring for it.
      if (!stick && drawn.length && !newBelow) { newBelow = true; if (!toLatest.hidden) toLatest.classList.add('news'); }
    }

    function markText(item) { return timeLabel(item.at, now()); }

    // Whether the line came or went, which changes how tall the conversation is: the caller keeps a reader at the
    // latest message then. New words on a line already there change nothing's place.
    function paintTail() {
      const at = model.lastAt, t = now();
      const quiet = at !== null && model.items.length > 0 && t - at >= QUIET_MS;
      // At work with nothing new for a while (a command that takes minutes): how long, on the line that says it is
      // working, so a chat that is busy can be told from one that is stuck.
      const busy = el.dataset.state === 'busy';
      const still = busy && quiet ? workingText(at, t) : 'Working…';
      if (working.textContent !== still) { working.textContent = still; working.title = busy && quiet ? fullTime(at) : ''; }
      const show = quiet && !busy;
      const text = show ? `Last message ${since(at, t)}, ${timeLabel(at, t, true)}` : '';
      const moved = tail.hidden === show;
      if (moved || (show && tail.textContent !== text)) { tail.hidden = !show; tail.textContent = text; tail.title = show ? fullTime(at) : ''; }
      return moved;
    }

    // Times are worded from now ("Yesterday", "3 days ago"), and a pane stays open for days: they are read again
    // when the pane is come back to and on a slow timer, and written only where the words changed.
    // On the timer only a pane that can be seen is worded again. The words of every pane change together (each
    // minute after a turn, and all of them at midnight), and a deck's worth of hidden panes laid out again in one
    // frame is a stall for the one being read. A hidden pane is worded when it is come back to.
    function retime(onTimer) {
      if (closed && model.ended === null) return;
      if (onTimer && (away() || (typeof el.checkVisibility === 'function' && !el.checkVisibility({ visibilityProperty: true })))) return;
      const moved = paintTail();
      for (const item of model.items) {
        if (item.kind !== 'time') continue;
        const node = nodes.get(item), text = markText(item);
        if (node && node.textContent !== text) node.textContent = text;
      }
      if (moved && atLatest) scroll.scrollTop = scroll.scrollHeight;
    }
    clocks.add(retime);

    function paintStatus() {
      const state = !connected && model.ended === null ? 'offline' : model.state;
      el.dataset.state = state;
      working.hidden = state !== 'busy';
      stateText.textContent = preparing ? 'Preparing image…'
        : resuming ? 'Resuming…'
        : reloading ? 'Reloading skills…'
        : state === 'waiting' ? 'Answer required'
        : state === 'ended' ? (model.ended === '' ? 'Session ended' : `Session ended (exit ${model.ended})`)
        : state === 'offline' ? 'Reconnecting…'
        : '';
      const nothing = !input.value.trim() && !shots.length;
      const stop = state === 'busy' && nothing;
      if (action.classList.contains('stop') !== stop || !action.firstChild) {
        action.innerHTML = stop ? SQUARE : ARROW;
        action.classList.toggle('stop', stop);
        action.setAttribute('aria-label', stop ? 'Stop' : 'Send');
        action.title = stop ? 'Stop (Esc)' : 'Send (Enter)';
      }
      action.disabled = state === 'ended' || state === 'offline' || preparing || !!resuming || !!choosing || (!stop && nothing);
      input.disabled = state === 'ended';
      input.placeholder = !choosing ? 'Message ' + model.catalog.agent : opts.touch ? 'Type to filter' : 'Type to filter, Enter to open, Esc to close';
      paintPickers(state);
      paintMeta();
      paintTasks();
      paintSteps();
      paintGoal();
      if (mcpOpen) syncMcpTurnState();
    }

    function syncMetaStrip() {
      metaStrip.hidden = diffPill.hidden && queuePill.hidden && bgBtn.hidden;
    }

    function paintTasks() {
      const tasks = Array.isArray(model.bgTasks) ? model.bgTasks : [];
      bgBtn.hidden = !(model.catalog.bgTasks && connected && model.state === 'busy');
      syncMetaStrip();
      tasksBar.textContent = '';
      if (!tasks.length) {
        tasksBar.hidden = true;
        return;
      }
      tasksBar.hidden = false;
      for (const t of tasks) {
        const itemRow = h('div', 'tasks-row');
        const badge = h('span', 'steps-badge active', t.subagent || t.type.replace(/^local_/, '') || 'task');
        const desc = h('span', 'tasks-desc', t.description || t.id);
        desc.title = `${t.type} (${t.id})`;
        itemRow.append(badge, desc);
        if (t.canOutput) {
          const outBtn = h('button', 'goal-btn', 'Output');
          outBtn.type = 'button';
          outBtn.addEventListener('click', () => sendTaskAction('output', t.id));
          itemRow.appendChild(outBtn);
        }
        const stopBtn = h('button', 'goal-btn', 'Stop');
        stopBtn.type = 'button';
        stopBtn.addEventListener('click', () => { stopBtn.disabled = true; sendTaskAction('stop', t.id); });
        itemRow.appendChild(stopBtn);
        tasksBar.appendChild(itemRow);
      }
    }

    function paintMeta() {
      if (model.queueCount > 0) {
        queuePill.hidden = false;
        queuePill.textContent = `${model.queueCount} queued`;
        queuePill.title = `${model.queueCount} follow-up ${model.queueCount === 1 ? 'message' : 'messages'} queued on Codex`;
      } else {
        queuePill.hidden = true;
      }
      const ds = diffSummary(model.turnDiff);
      if (ds) {
        diffPill.hidden = false;
        diffPill.textContent = `+${ds.added} -${ds.removed} · ${ds.files} ${ds.files === 1 ? 'file' : 'files'}`;
        diffPill.title = diffExpanded ? 'Hide turn diff' : 'Show turn diff';
        diffPill.classList.toggle('open', diffExpanded);
      } else {
        diffPill.hidden = true;
        diffExpanded = false;
      }
      syncMetaStrip();
      diffBar.textContent = '';
      if (!ds || !diffExpanded) {
        diffBar.hidden = true;
        return;
      }
      diffBar.hidden = false;
      const head = h('div', 'diff-bar-head');
      head.append(h('span', 'diff-bar-title', `Turn diff · ${ds.files} ${ds.files === 1 ? 'file' : 'files'} (+${ds.added} -${ds.removed})`));
      const close = h('button', 'steps-dismiss', '×');
      close.type = 'button';
      close.title = 'Close diff';
      close.setAttribute('aria-label', 'Close diff');
      close.addEventListener('click', () => { diffExpanded = false; paintMeta(); });
      head.appendChild(close);
      const box = h('div', 'diff diff-bar-body');
      const lines = model.turnDiff.split('\n');
      for (const line of lines.slice(0, 400)) box.appendChild(h('div', 'diff-line ' + diffKind(line), line));
      if (lines.length > 400) box.appendChild(h('div', 'diff-line same', `… ${lines.length - 400} more lines`));
      diffBar.append(head, box);
    }

    function disarmGoalClear() {
      if (goalClearTimer) { clearTimeout(goalClearTimer); goalClearTimer = 0; }
      goalClearArmed = false;
    }

    function sendGoalAction(subtype, fields) {
      if (goalBusy || !connected || model.state === 'ended') return;
      goalBusy = true;
      disarmGoalClear();
      paintGoal();
      if (!sendLine(Wire.set(subtype, fields))) {
        goalBusy = false;
        paintGoal();
      }
    }

    function paintSteps() {
      const sum = stepsSummary(model.steps, model.busy);
      stepsBar.textContent = '';
      if (!sum || !sum.visible || stepsDismissedRev === model.stepsRev) {
        stepsBar.hidden = true;
        return;
      }
      stepsBar.hidden = false;
      stepsBar.classList.toggle('expanded', stepsExpanded);
      const head = h('div', 'steps-head');
      const toggle = h('button', 'steps-toggle');
      toggle.type = 'button';
      toggle.setAttribute('aria-expanded', String(stepsExpanded));
      toggle.append(
        h('span', 'steps-badge ' + sum.tone, sum.badge),
        h('span', 'steps-headline', sum.headline),
        h('span', 'steps-caret', stepsExpanded ? '▾' : '▸'),
      );
      toggle.addEventListener('click', () => { stepsExpanded = !stepsExpanded; paintSteps(); });

      const dismiss = h('button', 'steps-dismiss', '×');
      dismiss.type = 'button';
      dismiss.title = 'Hide checklist';
      dismiss.setAttribute('aria-label', 'Hide checklist');
      dismiss.addEventListener('click', () => { stepsDismissedRev = model.stepsRev; paintSteps(); });

      head.append(toggle, dismiss);
      stepsBar.appendChild(head);

      if (!stepsExpanded) return;
      if (model.steps.explanation) stepsBar.appendChild(h('div', 'steps-note', model.steps.explanation));
      const list = h('ol', 'steps-list');
      const win = stepWindow(model.steps.items, 7);
      if (win.before > 0) list.appendChild(h('li', 'steps-more', `⋮ ${win.before} earlier`));
      for (const s of win.slice) {
        const li = h('li', 'steps-item ' + s.status);
        const mark = s.status === 'done' ? '✓' : s.status === 'in_progress' ? '●' : s.status === 'failed' ? '✕' : s.status === 'skipped' ? '–' : '○';
        li.append(h('span', 'steps-mark', mark), h('span', 'steps-label', s.status === 'in_progress' && s.activeForm ? s.activeForm : s.title));
        list.appendChild(li);
      }
      if (win.after > 0) list.appendChild(h('li', 'steps-more', `⋮ ${win.after} more`));
      stepsBar.appendChild(list);
    }

    function paintGoal() {
      const g = model.goal;
      goalBar.textContent = '';
      if (!g) {
        goalBar.hidden = true;
        goalExpanded = false;
        disarmGoalClear();
        return;
      }
      goalBar.hidden = false;
      goalBar.classList.toggle('expanded', goalExpanded);
      const info = goalStatusInfo(g.status);
      const top = h('div', 'goal-row');
      const status = h('span', 'goal-status ' + info.tone);
      status.append(h('span', 'goal-dot'), h('span', '', info.label));

      const bodyBtn = h('button', 'goal-text', g.objective || 'Goal');
      bodyBtn.type = 'button';
      bodyBtn.title = goalExpanded ? 'Collapse goal' : (g.objective || 'Expand goal');
      bodyBtn.setAttribute('aria-expanded', String(goalExpanded));
      bodyBtn.addEventListener('click', () => { goalExpanded = !goalExpanded; paintGoal(); });

      const actions = h('div', 'goal-actions');
      const disabled = goalBusy || !connected || model.state === 'ended';
      if (info.canResume) {
        const resumeBtn = h('button', 'goal-btn primary', goalBusy ? 'Resuming…' : 'Resume');
        resumeBtn.type = 'button';
        resumeBtn.disabled = disabled;
        resumeBtn.addEventListener('click', () => sendGoalAction('set_goal', { status: 'active' }));
        actions.appendChild(resumeBtn);
      } else if (info.canPause) {
        const pauseBtn = h('button', 'goal-btn', goalBusy ? 'Pausing…' : 'Pause');
        pauseBtn.type = 'button';
        pauseBtn.disabled = disabled;
        pauseBtn.addEventListener('click', () => sendGoalAction('set_goal', { status: 'paused' }));
        actions.appendChild(pauseBtn);
      }
      const clearBtn = h('button', 'goal-btn clear' + (goalClearArmed ? ' armed' : ''), goalClearArmed ? 'Clear?' : '×');
      clearBtn.type = 'button';
      clearBtn.disabled = disabled;
      clearBtn.title = goalClearArmed ? 'Click again to clear this goal' : 'Clear goal';
      clearBtn.setAttribute('aria-label', goalClearArmed ? 'Confirm clear goal' : 'Clear goal');
      clearBtn.addEventListener('click', () => {
        if (goalClearArmed) { sendGoalAction('clear_goal', {}); return; }
        goalClearArmed = true;
        if (goalClearTimer) clearTimeout(goalClearTimer);
        goalClearTimer = setTimeout(() => { goalClearTimer = 0; goalClearArmed = false; paintGoal(); }, 4000);
        paintGoal();
      });
      actions.appendChild(clearBtn);

      top.append(status, bodyBtn, actions);
      goalBar.appendChild(top);

      const meta = formatGoalMeta(g);
      if (meta && (goalExpanded || !opts.touch)) {
        goalBar.appendChild(h('div', 'goal-meta', meta));
      }
    }

    function options(select, pairs, value) {
      const want = pairs.map(p => p.join('\u0000')).join('\u0001');
      if (select.dataset.options !== want) {
        select.dataset.options = want;
        select.textContent = '';
        let under = select, heading = '';
        for (const [v, label, title, group] of pairs) {
          if ((group || '') !== heading) {
            heading = group || '';
            under = select;
            if (heading) { under = document.createElement('optgroup'); under.label = heading; select.appendChild(under); }
          }
          const o = document.createElement('option');
          o.value = v;
          o.textContent = label;
          if (title) o.title = title;
          under.appendChild(o);
        }
      }
      if (document.activeElement !== select) select.value = value;
      fit(select);
    }

    // A select is as wide as its longest option unless told otherwise; these are as wide as the choice they show.
    const ruler = h('span', 'pick-ruler');
    el.appendChild(ruler);
    // Measuring makes the browser lay the page out there and then, and this is asked on every drawing and every key
    // typed: it is done only when the words shown, or the look they are set in, have changed.
    let looks = 0;
    function fit(select) {
      const shown = select.selectedOptions[0];
      const text = shown ? shown.textContent : '';
      const fitted = looks + '\u0000' + text;
      if (select.dataset.fitted === fitted) return;
      ruler.textContent = text;
      // Its padding and edge differ between a desktop and a phone: read, not assumed.
      const box = getComputedStyle(select);
      const around = ['paddingLeft', 'paddingRight', 'borderLeftWidth', 'borderRightWidth'].reduce((sum, side) => sum + (parseFloat(box[side]) || 0), 0);
      const wide = ruler.getBoundingClientRect().width;
      select.style.width = Math.ceil(wide) + Math.ceil(around) + 'px';
      // Words that measured nothing were not laid out (a pane not on the page yet): they are measured again.
      if (wide > 0 || !text) select.dataset.fitted = fitted;
    }

    // The session's model, effort and permission mode, as the CLI lists and reports them. Nothing shows until it has:
    // a host from before these were sent has no list, and a picker that cannot say what is in force is worse than none.
    function paintPickers(state) {
      const { models } = model.catalog;
      const s = model.settings;
      const live = models.length > 0 && state !== 'ended';
      const inForce = live ? modelInForce(models, s.model, pickedModel) : null;
      modelPick.hidden = !live || !s.model;
      effortPick.hidden = !live || !s.effort;
      modePick.hidden = !live || !s.mode;
      addImage.hidden = !hostTakesImages || state === 'ended';
      for (const p of [modelPick, effortPick, modePick]) p.disabled = state === 'offline';
      if (!live) return;
      // Three full labels do not fit across a phone: there the model drops its "Claude" and the mode is one word.
      const narrow = !!opts.touch && el.clientWidth < 600;
      const modelPairs = models.map(m => {
        const { group, label } = modelLabel(m.value, m.name);
        return [m.value, narrow ? shortModel(label) : label, m.description || '', group];
      });
      if (!inForce && s.model) modelPairs.push([s.model, s.model, '']);
      options(modelPick, modelPairs, inForce ? inForce.value : s.model);
      const levels = inForce && inForce.efforts && inForce.efforts.length ? inForce.efforts.slice() : EFFORTS.slice();
      if (s.effort && !levels.includes(s.effort)) levels.push(s.effort);
      options(effortPick, levels.map(l => [l, l, 'Effort']), s.effort);
      const modes = model.catalog.modes;
      const modePairs = modes.map(m => [m[0], narrow ? m[2] || m[1] : m[1]]);
      if (s.mode && !modes.some(m => m[0] === s.mode)) modePairs.push([s.mode, s.mode]);
      options(modePick, modePairs, s.mode);
    }

    function change(select, line) {
      if (!sendLine(line)) paintStatus();
      input.focus();
    }
    modelPick.addEventListener('change', () => { pickedModel = modelPick.value; change(modelPick, Wire.set('set_model', { model: modelPick.value })); });
    effortPick.addEventListener('change', () => change(effortPick, Wire.set('apply_flag_settings', { settings: { effortLevel: effortPick.value } })));
    modePick.addEventListener('change', () => change(modePick, Wire.set('set_permission_mode', { mode: modePick.value })));
    // Losing focus without a choice puts back what is in force; a choice is put back by the session's own answer.
    for (const p of [modelPick, effortPick, modePick]) {
      p.addEventListener('blur', () => schedule());
      p.addEventListener('change', () => fit(p));
    }

    // Builds the element for an item, or updates the one it has and returns it.
    function render(item, node) {
      switch (item.kind) {
        case 'time': {
          node = node || h('div', 'time-mark');
          node.textContent = markText(item);
          node.title = fullTime(item.at);
          return node;
        }
        case 'user': {
          node = node || h('div', 'msg user');
          node.classList.toggle('pending', !!item.pending);
          node.textContent = '';
          node.title = item.at ? fullTime(item.at) : '';
          if (item.text) node.appendChild(h('div', 'user-text', item.text));
          if (item.images && item.images.length) {
            const strip = h('div', 'user-images');
            for (const url of item.images) { const img = document.createElement('img'); img.src = url; img.alt = 'Attached image'; strip.appendChild(img); }
            node.appendChild(strip);
          } else if (item.imageCount) {
            node.appendChild(h('div', 'user-attached', item.imageCount === 1 ? '1 image attached' : `${item.imageCount} images attached`));
          }
          if (item.docs && item.docs.length) {
            const strip = h('div', 'user-docs');
            for (const name of item.docs) {
              const pill = h('span', 'user-doc');
              pill.append(h('span', 'doc-badge', 'PDF'), h('span', 'doc-name', name));
              strip.appendChild(pill);
            }
            node.appendChild(strip);
          } else if (item.docCount) {
            node.appendChild(h('div', 'user-attached', item.docCount === 1 ? '1 PDF attached' : `${item.docCount} PDFs attached`));
          }
          if (item.audios && item.audios.length) {
            const strip = h('div', 'user-docs');
            for (const name of item.audios) {
              const pill = h('span', 'user-doc');
              pill.append(h('span', 'doc-badge', 'AUDIO'), h('span', 'doc-name', name));
              strip.appendChild(pill);
            }
            node.appendChild(strip);
          } else if (item.audioCount) {
            node.appendChild(h('div', 'user-attached', item.audioCount === 1 ? '1 audio attached' : `${item.audioCount} audio files attached`));
          }
          if (!item.pending && (model.catalog.fork || (model.catalog.rewind && (item.uuid || item.turnId)))) {
            const bar = h('div', 'msg-actions');
            if (model.catalog.fork) {
              const fk = h('button', 'msg-act', 'Fork');
              fk.type = 'button';
              fk.title = 'Fork conversation from here';
              fk.addEventListener('click', () => sendFork(item));
              bar.appendChild(fk);
            }
            if (model.catalog.rewind && (item.uuid || item.turnId)) {
              const isArmed = armedRewind && armedRewind.item === item;
              const rw = h('button', 'msg-act' + (isArmed ? ' armed' : ''), isArmed ? armedRewind.label : 'Rewind');
              rw.type = 'button';
              rw.title = isArmed ? 'Click again to rewind' : 'Rewind to this turn';
              rw.addEventListener('click', () => requestRewind(item, !isArmed));
              bar.appendChild(rw);
            }
            node.appendChild(bar);
          }
          return node;
        }
        case 'assistant': {
          node = node || h('div', 'msg assistant md');
          node.classList.toggle('draft', !!item.draft);
          node.innerHTML = markdown(item.text, !opts.touch);
          decorate(node, !item.draft);
          return node;
        }
        case 'thinking': {
          if (!node) {
            node = h('details', 'thinking');
            const summary = h('summary');
            summary.append(h('span', 'thinking-word', 'Thinking'), h('span', 'thinking-gist'));
            node.append(summary, h('div', 'thinking-body'));
          }
          node.querySelector('.thinking-body').textContent = item.text;
          // Folded, it says what the thought is about: a column of rows that all say "Thinking" says nothing.
          const gist = thoughtGist(item.text), said = node.querySelector('.thinking-gist');
          if (said.textContent !== gist) said.textContent = gist;
          return node;
        }
        case 'note': {
          node = node || h('div', 'note ' + (item.tone || 'plain'));
          node.textContent = item.text;
          if (item.detail) node.title = clip(item.detail, 2000);
          return node;
        }
        case 'tools': return renderRun(item, node);
        case 'tool': return renderTool(item, openIn(node));
        case 'swarm': return renderSwarm(item, node);
        case 'post': return node || renderPost(item);
      }
      return node || h('div');
    }

    function renderSwarm(item, node) {
      node = node || h('div', 'swarm');
      node.textContent = '';
      const words = item.members.map(m => swarmWord(m, item.ended));
      const working = words.filter(w => w === 'working').length;
      const head = h('div', 'swarm-head');
      head.append(h('span', 'swarm-word', 'Swarm'), h('span', 'swarm-title', item.title));
      head.appendChild(h('span', 'swarm-count', `${item.members.length} ${item.members.length === 1 ? 'member' : 'members'}` + (working ? `, ${working} working` : '')));
      if (opts.boardUrl) {
        const openBtn = h('button', 'swarm-open', 'Open board');
        openBtn.type = 'button';
        openBtn.title = opts.touch ? 'Open the live swarm board' : 'Open the live swarm board (Alt+S)';
        openBtn.addEventListener('click', () => openBoard());
        head.appendChild(openBtn);
      }
      node.appendChild(head);
      if (!item.members.length) node.appendChild(h('div', 'swarm-none', 'No members yet'));
      item.members.forEach((m, i) => {
        const row = h('div', 'swarm-member');
        row.dataset.state = words[i];
        if (m.failed && words[i] !== 'stopped') row.dataset.failed = '';
        const who = h('div', 'swarm-who');
        who.appendChild(h('span', 'swarm-name', m.name));
        if (m.role) who.appendChild(h('span', 'swarm-role', m.role));
        who.append(h('span', 'swarm-state', m.failed && words[i] !== 'stopped' ? words[i] + ', last step failed' : words[i]),
          h('span', 'swarm-steps', m.steps === 1 ? '1 step' : `${m.steps} steps`));
        row.appendChild(who);
        if (words[i] === 'working' && m.activity) {
          const doing = h('div', 'swarm-activity', m.activity);
          doing.title = m.activity;
          row.appendChild(doing);
        }
        node.appendChild(row);
      });
      return node;
    }

    function renderPost(item) {
      const node = h('div', 'swarm-post');
      const head = h('div', 'post-head');
      head.append(h('span', 'post-agent', item.agent || 'unnamed'), h('span', 'post-seq', '#' + item.seq));
      if (item.at) head.title = fullTime(item.at);
      node.appendChild(head);
      const body = h('div', 'md post-text');
      body.innerHTML = markdown(item.text, !opts.touch);
      decorate(body, true);
      if (!postFolds(item.text)) { node.appendChild(body); return node; }
      const fold = h('details', 'post-fold');
      const summary = h('summary');
      summary.append(h('span', 'post-gist', thoughtGist(item.text)), h('span', 'post-more'));
      fold.append(summary, body);
      node.appendChild(fold);
      return node;
    }

    // Links open outside, code blocks get a copy button, and a finished block in a named language is coloured.
    // highlight.js escapes what it is given and returns only spans, so its output goes in after the scrub.
    function decorate(node, colour) {
      if (colour && root.hljs) {
        for (const code of node.querySelectorAll('pre > code[class^="language-"]')) {
          const language = code.className.slice('language-'.length);
          if (!root.hljs.getLanguage(language)) continue;
          try { code.innerHTML = root.hljs.highlight(code.textContent || '', { language, ignoreIllegals: true }).value; } catch { }
        }
      }
      for (const a of node.querySelectorAll('a[href]')) {
        // Where a link to a file goes is not on show anywhere else (the deck has no status bar).
        if (FILE_LINK.test(a.getAttribute('href'))) a.title = a.getAttribute('href');
        a.addEventListener('click', ev => { ev.preventDefault(); post({ type: 'open', uri: a.getAttribute('href') }); });
      }
      for (const pre of node.querySelectorAll('pre')) {
        const copy = h('button', 'copy', 'Copy');
        copy.type = 'button';
        copy.addEventListener('click', () => {
          post({ type: 'copy', text: (pre.querySelector('code') || pre).textContent || '' });
          copy.textContent = 'Copied';
          setTimeout(() => { copy.textContent = 'Copy'; }, 1200);
        });
        pre.appendChild(copy);
      }
      if (canSwarmBoard() && !node.closest('.swarm-board')) {
        for (const p of node.querySelectorAll('p')) {
          if (!isOpenBoardHint(p.textContent)) continue;
          p.classList.add('swarm-hint-row');
          const btn = h('button', 'swarm-open', 'Open live board');
          btn.type = 'button';
          btn.title = opts.touch ? 'Open the live swarm board' : 'Open the live swarm board (Alt+S)';
          btn.addEventListener('click', () => openBoard());
          p.appendChild(btn);
        }
      }
    }

    // A run of calls is one line that opens to its calls; a run of one is just that call.
    // The calls a reader has opened in what is drawn now, so that drawing it again leaves them open.
    function openIn(node) {
      const open = new Set();
      if (!node) return open;
      for (const d of node.querySelectorAll('details[data-tool]')) if (d.open) open.add(d.dataset.tool);
      if (node.dataset.tool && node.open) open.add(node.dataset.tool);
      return open;
    }

    function renderRun(run, node) {
      const open = openIn(node);
      if (run.tools.length === 1) return renderTool(run.tools[0], open);
      const overview = runOverview(run.tools);
      // A run already drawn is kept, and only the calls that changed are drawn again. Each call is a <details>, and
      // making hundreds of them afresh for every call and result held the page for tens of milliseconds each time.
      const kept = node && node.classList.contains('tool-run') ? node : null;
      const fresh = kept || h('details', 'tool-run');
      if (overview.asking) fresh.open = true;
      if (fresh.dataset.state !== overview.state) fresh.dataset.state = overview.state;
      const summary = kept ? kept.firstElementChild : h('summary');
      summary.textContent = '';
      const latest = overview.going;
      summary.append(h('span', 'tool-name', overview.words),
        h('span', 'tool-brief' + ((overview.running ? briefIsProse(latest.input) : overview.about) ? ' plain' : ''), overview.running ? `${latest.name} ${toolBrief(latest.name, latest.input)}` : overview.about || overview.breakdown));
      const word = overview.asking ? 'answer required' : overview.running ? 'running' : overview.failed ? `${overview.failed} failed` : '';
      if (word) summary.appendChild(h('span', 'tool-state', word));
      const body = kept ? kept.lastElementChild : h('div', 'run-body');
      if (!kept) fresh.append(summary, body);
      run.tools.forEach((tool, i) => {
        const now = body.children[i], same = !!now && now.dataset.tool === tool.id;
        if (same && now.drawnRev === tool.rev) return;
        const drawn = renderTool(tool, open);
        drawn.drawnRev = tool.rev;
        if (same) now.replaceWith(drawn);
        else body.insertBefore(drawn, now || null);
      });
      while (body.children.length > run.tools.length) body.lastElementChild.remove();
      return fresh;
    }

    // `open` names the calls that were open before this drawing.
    function renderTool(item, open) {
      if (item.name === 'ExitPlanMode') return renderPlan(item);
      const fresh = h('details', 'tool');
      fresh.dataset.tool = item.id;
      const req = item.request;
      const asking = req && req.open;
      // A question from inside a subagent is under the subagent's call, which opens to show it.
      const within = !asking && asks(item);
      fresh.open = open.has(item.id) || !!asking || within;
      // A subagent's call that never got its result is over once the subagent is.
      const over = item.stopped || (item.parent && item.parent.task && !taskRunning(item.parent));
      const state = asking || within ? 'asking' : taskRunning(item) ? 'running'
        : item.result ? (item.result.error ? 'failed' : 'done') : req && req.decision === 'deny' ? 'failed' : over ? 'stopped' : 'running';
      fresh.dataset.state = state;
      const summary = h('summary');
      // A timer that has been set is not doing anything: it is waiting to fire.
      const word = { asking: 'answer required', failed: req && req.decision === 'deny' ? 'declined' : 'failed', stopped: 'stopped', running: OUTLIVES_TURN.has(item.name) ? 'waiting' : 'running' }[state];
      summary.append(h('span', 'tool-name', item.name), h('span', 'tool-brief' + (briefIsProse(item.input) ? ' plain' : ''), toolBrief(item.name, item.input)));
      if (word) summary.appendChild(h('span', 'tool-state', word));
      const step = liveStep(item);
      if (step) summary.appendChild(h('span', 'tool-live', step));
      fresh.appendChild(summary);
      const body = h('div', 'tool-body');
      if (item.name === 'AskUserQuestion') body.appendChild(questionCard(item));
      else {
        const detail = toolDetail(item);
        if (detail) body.appendChild(detail);
        if (asking) body.appendChild(permissionCard(req));
        if (item.guardian) body.appendChild(guardianCard(item.guardian));
      }
      if (item.children && item.children.length) body.appendChild(subActivity(item.children, open));
      if (item.result) {
        // A line that only says it worked is a line, not a block of output.
        const text = item.result.text.trim();
        if (!item.result.error && text.length <= 160 && !text.includes('\n')) { if (text) body.appendChild(h('div', 'tool-verdict', text)); }
        else body.appendChild(h('pre', 'tool-result' + (item.result.error ? ' error' : ''), clip(item.result.text, 12000)));
      } else if (item.liveOutput) {
        body.appendChild(h('pre', 'tool-result tool-live-out', clip(item.liveOutput, 12000)));
      }
      if (!body.firstChild) fresh.classList.add('bare');
      fresh.appendChild(body);
      return fresh;
    }

    // What a subagent did, in order: its calls, each opening like any other, and what it said between them.
    function subActivity(children, open) {
      const box = h('div', 'sub');
      const shown = children.slice(-SUB_SHOWN);
      if (shown.length < children.length) box.appendChild(h('div', 'sub-said', `… ${children.length - shown.length} earlier steps`));
      for (const child of shown) {
        if (child.kind === 'tool') box.appendChild(renderTool(child, open));
        else box.appendChild(h('div', 'sub-said', clip(child.text, 600)));
      }
      return box;
    }

    // What the call was asked to do, in the shape it is easiest to read: an edit as what went and what came,
    // a new file as its text, a command as the command; anything else as the input it was given.
    function toolDetail(item) {
      const input = item.input || {};
      if (typeof input.old_string === 'string' && typeof input.new_string === 'string') {
        const box = h('div', 'diff');
        const lines = lineDiff(input.old_string, input.new_string);
        for (const line of lines.slice(0, 400)) box.appendChild(h('div', 'diff-line ' + (line.op === '-' ? 'del' : line.op === '+' ? 'add' : 'same'), line.op + ' ' + line.text));
        if (lines.length > 400) box.appendChild(h('div', 'diff-line same', `… ${lines.length - 400} more lines`));
        return box;
      }
      // A change that arrives as a diff already (Codex): each line says by its first character what it is.
      if (typeof input.diff === 'string' && input.diff) {
        const box = h('div', 'diff');
        const lines = input.diff.split('\n');
        for (const line of lines.slice(0, 400)) box.appendChild(h('div', 'diff-line ' + diffKind(line), line));
        if (lines.length > 400) box.appendChild(h('div', 'diff-line same', `… ${lines.length - 400} more lines`));
        return box;
      }
      if (typeof input.content === 'string' && (input.file_path || input.path)) return h('pre', 'tool-input', clip(input.content, 6000));
      // A command the line above already shows whole is not shown again under it.
      if (typeof input.command === 'string') return toolBrief(item.name, input) === input.command.trim() ? null : h('pre', 'tool-input', clip(input.command, 6000));
      // A subagent's job is prose written for it.
      if (typeof input.prompt === 'string' && input.prompt) return h('div', 'tool-prose', clip(input.prompt, 6000));
      // A call that was given nothing (the advisor reads the conversation itself) has nothing to show here.
      if (Object.keys(input).length === 0) return null;
      return h('pre', 'tool-input', clip(JSON.stringify(input, null, 2), 6000));
    }

    // A plan is something to read and answer, so it is shown whole: the plan, then how to go on.
    function renderPlan(item) {
      const box = h('div', 'plan');
      box.dataset.tool = item.id;
      const req = item.request;
      const open = req && req.open;
      const head = h('div', 'plan-head');
      head.appendChild(h('span', 'plan-title', 'Plan'));
      // Read back from a transcript there is no request, only what came of it.
      const verdict = open ? 'approval required'
        : req ? (req.decision === 'allow' ? 'approved' : req.decision === 'deny' ? 'not approved' : 'not answered')
        : item.result ? (item.result.error ? 'not approved' : 'approved') : '';
      if (verdict) head.appendChild(h('span', 'tool-state', verdict));
      box.dataset.state = open ? 'asking' : 'done';
      box.appendChild(head);
      const plan = h('div', 'md plan-body');
      const text = planText(item);
      if (text) {
        plan.innerHTML = markdown(text, !opts.touch);
        decorate(plan, true);
        box.appendChild(plan);
      }
      if (!open) return box;

      const actions = h('div', 'ask');
      const label = h('label', 'plan-mode', 'After approval');
      const pick = document.createElement('select');
      pick.className = 'plan-pick';
      for (const mode of planExits(model.settings.resume)) {
        const o = document.createElement('option');
        o.value = mode;
        o.textContent = (MODES.find(m => m[0] === mode) || [mode, mode])[1];
        pick.appendChild(o);
      }
      label.appendChild(pick);
      actions.appendChild(label);
      const row = h('div', 'ask-row');
      const approve = h('button', 'primary', 'Approve plan');
      const keep = h('button', '', 'Keep planning');
      approve.type = keep.type = 'button';
      const sent = ok => { if (ok) approve.disabled = keep.disabled = pick.disabled = true; };
      approve.addEventListener('click', () => sent(sendLine(Wire.allow(req, null, [{ type: 'setMode', mode: pick.value, destination: 'session' }]))));
      keep.addEventListener('click', () => sent(sendLine(Wire.deny(req, 'The user wants to keep planning. Ask what to change, or revise the plan.'))));
      row.append(approve, keep);
      actions.appendChild(row);
      box.appendChild(actions);
      return box;
    }

    function permissionCard(req) {
      const card = h('div', 'ask');
      card.appendChild(h('div', 'ask-title', 'Permission required'));
      if (req.description) card.appendChild(h('div', 'ask-text', req.description));
      const always = alwaysOffer(req.suggestions);
      const row = h('div', 'ask-row' + (always ? ' three' : ''));
      const allow = h('button', 'primary', 'Allow');
      const deny = h('button', '', 'Deny');
      const buttons = [allow, deny];
      allow.type = deny.type = 'button';
      const sent = ok => { if (ok) for (const b of buttons) b.disabled = true; };
      allow.addEventListener('click', () => sent(sendLine(Wire.allow(req))));
      deny.addEventListener('click', () => sent(sendLine(Wire.deny(req))));
      row.appendChild(allow);
      if (always) {
        const remember = h('button', '', always.label);
        remember.type = 'button';
        buttons.push(remember);
        remember.addEventListener('click', () => sent(sendLine(Wire.allow(req, null, req.suggestions))));
        row.appendChild(remember);
      }
      row.appendChild(deny);
      if (always && always.detail) {
        const rule = h('div', 'ask-rule', always.label + ' covers ');
        rule.appendChild(h('code', '', clip(always.detail, 600)));
        card.appendChild(rule);
      }
      card.appendChild(row);
      return card;
    }

    function guardianCard(g) {
      const card = h('div', 'ask guardian-card');
      const head = g.approved ? 'Guardian override approved' : `Guardian ${g.status || 'denied'}${g.riskLevel ? ' (' + g.riskLevel + ' risk)' : ''}`;
      card.appendChild(h('div', 'ask-title', head));
      if (g.rationale) card.appendChild(h('div', 'ask-text', g.rationale));
      if (!g.approved && g.reviewId) {
        const row = h('div', 'ask-row');
        const override = h('button', 'primary', 'Approve anyway');
        override.type = 'button';
        override.addEventListener('click', () => {
          if (sendLine(Wire.set('approve_guardian', { reviewId: g.reviewId }))) override.disabled = true;
        });
        row.appendChild(override);
        card.appendChild(row);
      }
      return card;
    }

    function questionCard(item) {
      const req = item.request;
      const questions = req && req.input && Array.isArray(req.input.questions) && req.input.questions.length
        ? req.input.questions
        : Array.isArray(item.input.questions) ? item.input.questions : [];
      const open = req && req.open;
      const card = h('div', 'ask');
      const structured = questions.some(q => q && (q.key || q.otherKey));
      const picks = questions.map(() => ({ options: [], other: '' }));
      const submit = h('button', 'primary', 'Answer');
      submit.type = 'button';
      const ready = () => questions.length > 0 && picks.every(p => p.options.length > 0 || p.other.length > 0);
      const send = () => {
        const answers = {};
        const elicit = structured ? {} : null;
        questions.forEach((q, qi) => {
          const p = picks[qi];
          const display = p.options.map(o => o.label || '').concat(p.other ? [p.other] : []).join(', ');
          answers[q.question] = display;
          if (elicit) {
            if (q.key && p.options.length) {
              elicit[q.key] = q.multiSelect ? p.options.map(o => o.id || o.label) : (p.options[0].id || p.options[0].label);
            }
            if (q.otherKey && p.other) elicit[q.otherKey] = p.other;
            else if (!q.otherKey && q.key && p.other && !p.options.length) elicit[q.key] = p.other;
          }
        });
        if (sendLine(Wire.allow(req, answers, null, elicit))) for (const b of card.querySelectorAll('button, input')) b.disabled = true;
      };
      questions.forEach((q, qi) => {
        const block = h('div', 'question');
        const header = q.header || (q.multiSelect ? 'Select all that apply' : '');
        if (header) block.appendChild(h('span', 'question-header', header));
        block.appendChild(h('div', 'ask-text', q.question || ''));
        const given = req && req.answers ? req.answers[q.question] : null;
        if (!open) {
          // Once answered there is nothing left to press: the question stays, with what was picked.
          if (given) {
            const line = h('div', 'answer', 'Answer: ');
            line.appendChild(h('b', '', String(given)));
            block.appendChild(line);
          }
          card.appendChild(block);
          return;
        }
        const list = Array.isArray(q.options) ? q.options : [];
        let otherInput = null;
        const sync = () => { submit.disabled = !ready(); };
        let optionsEl = null;
        if (list.length) {
          optionsEl = h('div', 'options');
          for (const o of list) {
            const b = h('button', 'option');
            b.type = 'button';
            const label = String(o.label || '');
            const rec = /^\(Recommended\)\s+/i.test(label);
            const labelEl = h('span', 'option-label');
            if (rec) {
              labelEl.append(h('span', 'option-rec', 'Recommended'), document.createTextNode(label.replace(/^\(Recommended\)\s+/i, '')));
            } else {
              labelEl.textContent = label;
            }
            b.append(labelEl, h('span', 'option-detail', o.description && o.description !== o.label ? o.description : ''));
            b.addEventListener('click', () => {
              const p = picks[qi];
              if (q.multiSelect) {
                const i = p.options.indexOf(o);
                if (i >= 0) p.options.splice(i, 1);
                else p.options.push(o);
                b.classList.toggle('picked', i < 0);
                sync();
              } else {
                for (const other of optionsEl.querySelectorAll('.option')) other.classList.remove('picked');
                b.classList.add('picked');
                p.options = [o];
                p.other = '';
                if (otherInput) otherInput.value = '';
                sync();
                if (questions.length === 1) send();
              }
            });
            optionsEl.appendChild(b);
          }
          block.appendChild(optionsEl);
        }
        if (q.allowOther !== false) {
          otherInput = document.createElement('input');
          otherInput.type = 'text';
          otherInput.className = 'other';
          otherInput.placeholder = list.length ? 'Something else…' : 'Type your answer…';
          otherInput.addEventListener('input', () => {
            const p = picks[qi];
            const text = otherInput.value.trim();
            p.other = text;
            if (text && !q.multiSelect && optionsEl) {
              for (const picked of optionsEl.querySelectorAll('.option.picked')) picked.classList.remove('picked');
              p.options = [];
            }
            sync();
          });
          otherInput.addEventListener('keydown', ev => { if (ev.key === 'Enter' && ready()) { ev.preventDefault(); send(); } });
          block.appendChild(otherInput);
        }
        card.appendChild(block);
      });
      if (open) {
        submit.disabled = true;
        submit.addEventListener('click', send);
        const row = h('div', 'ask-row');
        const skip = h('button', '', 'Skip');
        skip.type = 'button';
        skip.addEventListener('click', () => { if (sendLine(Wire.deny(req))) for (const b of card.querySelectorAll('button, input')) b.disabled = true; });
        row.append(submit, skip);
        card.appendChild(row);
      } else if (req && req.decision && req.decision !== 'allow') {
        card.appendChild(h('div', 'tool-verdict', req.decision === 'cancelled' ? 'Not answered' : 'Skipped'));
      }
      return card;
    }

    // ---- composing ----

    function grow() {
      input.style.height = 'auto';
      input.style.height = Math.min(input.scrollHeight, Math.max(120, el.clientHeight * 0.4)) + 'px';
    }

    // What is typed and not sent is kept by conversation, so a session restarted under it (an update does that
    // to one left alone) comes back with the words still in the box.
    function keepDraft() {
      if (!draftKey) return;
      try { if (input.value) localStorage.setItem(draftKey, input.value); else localStorage.removeItem(draftKey); } catch { }
    }

    function takeDraft(session) {
      if (!session || draftKey === DRAFT_PREFIX + session) return;
      draftKey = DRAFT_PREFIX + session;
      let kept = '';
      try { kept = localStorage.getItem(draftKey) || ''; } catch { }
      if (kept && !input.value) { input.value = kept; grow(); paintStatus(); }
      else if (input.value) keepDraft();
    }

    // ---- earlier conversation ----

    function askEarlier() {
      const ask = model.historyAsk();
      if (asked || !ask || !ws || ws.readyState !== WebSocket.OPEN) return;
      asked = 'h' + nextAsk++;
      ws.send(JSON.stringify(Object.assign({ type: 'history', request: asked }, ask)));
      schedule();
    }

    // The page goes in above what is being read, which stays where it is on the screen.
    function gotEarlier(msg) {
      if (!asked || msg.request !== asked) return;
      asked = '';
      paged = true;
      const height = scroll.scrollHeight, top = scroll.scrollTop;
      model.prepend(Array.isArray(msg.lines) ? msg.lines : [], msg.next);
      paint();
      scroll.scrollTop = top + (scroll.scrollHeight - height);
    }

    earlier.addEventListener('click', askEarlier);

    let recall = new Recall(), recallSeeded = false;
    function seedRecall() {
      if (recallSeeded) return;
      recallSeeded = true;
      recall.seed(model.items.filter(i => i.kind === 'user' && !i.pending && typeof i.text === 'string').map(i => i.text));
    }
    function showRecalled(text) {
      if (text === null) return false;
      setBox(text);
      input.setSelectionRange(text.length, text.length);
      menuClosedFor = input.value;
      keepDraft();
      paintMenu();
      grow();
      paintStatus();
      return true;
    }
    // How far down the box a place in its text is drawn. A long line wraps into rows with no line break in them, so
    // the rows are measured: the text up to that place is laid out at the box's width, and a mark after it read.
    // Only Up and Down ask, so this layout is one a key at most.
    let rowRuler = null;
    function rowTop(at) {
      if (!rowRuler) {
        rowRuler = document.createElement('div');
        rowRuler.setAttribute('aria-hidden', 'true');
        rowRuler.style.cssText = 'position: absolute; top: 0; left: 0; visibility: hidden; pointer-events: none;';
        el.appendChild(rowRuler);
      }
      const look = getComputedStyle(input);
      for (const name of ['fontFamily', 'fontSize', 'fontWeight', 'fontStyle', 'letterSpacing', 'wordSpacing', 'lineHeight', 'textTransform', 'tabSize', 'wordBreak', 'overflowWrap'])
        rowRuler.style[name] = look[name];
      rowRuler.style.whiteSpace = 'pre-wrap';
      rowRuler.style.width = `${input.clientWidth - parseFloat(look.paddingLeft) - parseFloat(look.paddingRight)}px`;
      rowRuler.textContent = input.value.slice(0, at);
      const mark = document.createElement('span');
      mark.textContent = '​';
      rowRuler.appendChild(mark);
      return mark.offsetTop;
    }
    // Up on the top row of the box brings back the message before; Down on its bottom row, the one after. A row is
    // what the box shows, not what is between line breaks: Up anywhere lower moves the cursor up, as in any box.
    function recallKey(ev) {
      if ((ev.key !== 'ArrowUp' && ev.key !== 'ArrowDown') || ev.shiftKey || ev.altKey || ev.ctrlKey || ev.metaKey || ev.isComposing) return false;
      const start = input.selectionStart, end = input.selectionEnd;
      if (start !== end) return false;
      if (ev.key === 'ArrowUp') {
        if (input.value.slice(0, start).includes('\n') || rowTop(start) !== rowTop(0)) return false;
        seedRecall();
        if (!showRecalled(recall.older(input.value))) return false;
      } else {
        if (input.value.slice(end).includes('\n') || rowTop(end) !== rowTop(input.value.length)) return false;
        if (!showRecalled(recall.newer())) return false;
      }
      ev.preventDefault();
      return true;
    }

    async function submit() {
      const text = input.value.trim();
      const taken = shots.filter(s => !s.error);
      if ((!text && !taken.length) || preparing || resuming) return;
      if (text) { seedRecall(); recall.push(text); }
      if (text === '/' + RESUME.name && !taken.length && hostRevision >= 4) { openPicker(); return; }
      if (text === '/fork' && !taken.length && model.catalog.fork) {
        setBox('');
        keepDraft();
        paintMenu();
        grow();
        sendFork(null);
        return;
      }
      const cdMatch = !taken.length && model.catalog.cd ? /^\/cd(?:\s+([\s\S]*))?$/.exec(text) : null;
      if (cdMatch) {
        const dir = (cdMatch[1] || '').trim();
        setBox('');
        keepDraft();
        paintMenu();
        grow();
        if (!dir) { model.add({ kind: 'note', tone: 'plain', text: 'Usage: /cd <directory>' }); schedule(); return; }
        sendSetCwd(dir);
        return;
      }
      const btwQ = !taken.length && model.catalog.btw ? btwAsked(text) : null;
      if (btwQ !== null) {
        setBox('');
        keepDraft();
        paintMenu();
        grow();
        if (!btwQ) { model.add({ kind: 'note', tone: 'plain', text: 'Usage: /btw <question>' }); schedule(); return; }
        sendBtw(btwQ);
        return;
      }
      const naming = taken.length || hostRevision < 5 ? null : renameAsked(text);
      if (naming !== null) { rename(naming); return; }
      // Only where the host can do it: anywhere else the words go to the agent, which may have a /skills of its own.
      const wanted = taken.length || !model.catalog.reload ? null : skillsAsked(text);
      if (wanted !== null) { skills(wanted); return; }
      // `/swarm board` opens the deck's live board overlay instead of spending an Antigravity model turn.
      const boardReq = taken.length || !canSwarmBoard() ? null : swarmBoardAsked(text);
      if (boardReq !== null) {
        setBox('');
        keepDraft();
        paintMenu();
        grow();
        if (boardReq.usage) {
          model.add({ kind: 'note', tone: 'plain', text: 'Usage: /swarm board [--channel <name>]' });
          schedule();
          return;
        }
        if (opts.touch && document.activeElement === input) input.blur();
        openBoard({ channel: boardReq.channel });
        return;
      }
      const mcpReq = taken.length || !canMcp() ? null : mcpAsked(text);
      if (mcpReq !== null) {
        setBox('');
        keepDraft();
        paintMenu();
        grow();
        if (mcpReq.usage) {
          model.add({ kind: 'note', tone: 'plain', text: 'Usage: /mcp [list | enable <name> | disable <name> | remove <name> | add [--workspace] <name> <url|command> [args...]]' });
          schedule();
          return;
        }
        if (opts.touch && document.activeElement === input) input.blur();
        runMcpCommand(mcpReq);
        return;
      }
      if (taken.some(s => s.kind === 'document') && hostRevision > 0 && hostRevision < HOST_DOCUMENTS) {
        model.add({ kind: 'note', tone: 'plain', text: 'Restart this session to attach PDFs: it was started by an older version.' });
        schedule();
        return;
      }
      let payloads = [];
      if (taken.length) {
        preparing = true;
        paintStatus();
        try { payloads = await Promise.all(taken.map(s => s.ready)); }
        catch { preparing = false; paintShelf(); paintStatus(); return; }
        preparing = false;
      }
      if (!sendLine(Wire.user(Wire.content(text, payloads)))) { paintStatus(); return; }
      model.sent(
        text,
        taken.filter(s => s.kind === 'image').map(s => s.url),
        taken.filter(s => s.kind === 'document').map(s => s.name || 'document.pdf'),
        taken.filter(s => s.kind === 'audio').map(s => s.name || 'audio'),
      );
      shots = [];
      setBox('');
      keepDraft();
      paintShelf();
      paintMenu();
      grow();
      schedule();
      scroll.scrollTop = scroll.scrollHeight;
    }

    function interrupt() { if (model.state === 'busy' || model.state === 'waiting') sendLine(Wire.interrupt()); }

    // ---- attached images and PDFs ----

    const MAX_PDF_BYTES = 20 * 1024 * 1024;
    const MAX_AUDIO_BYTES = 20 * 1024 * 1024;
    const isPdfFile = f => !!f && (f.type === 'application/pdf' || /\.pdf$/i.test(String(f.name || '')));
    const isAudioFile = f => !!f && ((typeof f.type === 'string' && f.type.startsWith('audio/')) || /\.(mp3|wav|m4a|ogg|flac|aac|webm)$/i.test(String(f.name || '')));
    const isImageFile = f => !!f && typeof f.type === 'string' && f.type.startsWith('image/');
    function audioMime(file) {
      if (file && typeof file.type === 'string' && file.type.startsWith('audio/')) return file.type;
      const ext = (String(file && file.name || '').toLowerCase().match(/\.([a-z0-9]+)$/) || [])[1] || '';
      return ({ mp3: 'audio/mpeg', wav: 'audio/wav', m4a: 'audio/mp4', ogg: 'audio/ogg', flac: 'audio/flac', aac: 'audio/aac', webm: 'audio/webm' })[ext] || 'audio/mpeg';
    }
    function formatFileSize(bytes) {
      if (!Number.isFinite(bytes) || bytes <= 0) return '';
      if (bytes < 1024) return `${bytes} B`;
      if (bytes < 1024 * 1024) return `${Math.max(1, Math.round(bytes / 1024))} KB`;
      return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
    }

    // The image as the session gets it: as pasted when it is a kind and size the API takes, else redrawn smaller.
    async function prepare(file) {
      const MAX_SIDE = 2000, MAX_BYTES = 3.5 * 1024 * 1024;
      let blob = file;
      let type = file.type === 'image/jpg' ? 'image/jpeg' : file.type;
      const bitmap = await createImageBitmap(file);
      const scale = Math.min(1, MAX_SIDE / Math.max(bitmap.width, bitmap.height));
      if (scale < 1 || file.size > MAX_BYTES || !['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(type)) {
        const canvas = document.createElement('canvas');
        canvas.width = Math.max(1, Math.round(bitmap.width * scale));
        canvas.height = Math.max(1, Math.round(bitmap.height * scale));
        canvas.getContext('2d').drawImage(bitmap, 0, 0, canvas.width, canvas.height);
        blob = await new Promise(done => canvas.toBlob(done, 'image/png'));
        type = 'image/png';
        if (blob.size > MAX_BYTES) { blob = await new Promise(done => canvas.toBlob(done, 'image/jpeg', 0.85)); type = 'image/jpeg'; }
      }
      bitmap.close();
      const data = await new Promise((done, fail) => {
        const r = new FileReader();
        r.onload = () => done(String(r.result).split(',')[1] || '');
        r.onerror = () => fail(r.error);
        r.readAsDataURL(blob);
      });
      return { kind: 'image', mediaType: type, data };
    }

    async function preparePdf(file) {
      if (!file || file.size === 0) throw new Error('This PDF file is empty');
      if (file.size > MAX_PDF_BYTES) throw new Error('PDF is too large (max 20 MB)');
      const data = await new Promise((done, fail) => {
        const r = new FileReader();
        r.onload = () => done(String(r.result).split(',')[1] || '');
        r.onerror = () => fail(r.error);
        r.readAsDataURL(file);
      });
      if (!data) throw new Error('This PDF could not be read');
      return { kind: 'document', mediaType: 'application/pdf', data, name: file.name || 'document.pdf', size: file.size };
    }

    async function prepareAudio(file) {
      if (!file || file.size === 0) throw new Error('This audio file is empty');
      if (file.size > MAX_AUDIO_BYTES) throw new Error('Audio is too large (max 20 MB)');
      const data = await new Promise((done, fail) => {
        const r = new FileReader();
        r.onload = () => done(String(r.result).split(',')[1] || '');
        r.onerror = () => fail(r.error);
        r.readAsDataURL(file);
      });
      if (!data) throw new Error('This audio file could not be read');
      return { kind: 'audio', mediaType: audioMime(file), data, name: file.name || 'audio', size: file.size };
    }

    function attach(files) {
      let warnedOldPdf = false;
      for (const file of files) {
        if (isPdfFile(file)) {
          if (connected && hostRevision > 0 && hostRevision < HOST_DOCUMENTS) {
            if (!warnedOldPdf) {
              warnedOldPdf = true;
              model.add({ kind: 'note', tone: 'plain', text: 'Restart this session to attach PDFs: it was started by an older version.' });
              schedule();
            }
            continue;
          }
          const name = file.name || 'document.pdf';
          const shot = { id: nextShot++, kind: 'document', name, size: file.size || 0, url: '', error: '' };
          shot.ready = preparePdf(file);
          shot.ready.catch(err => { shot.error = err && err.message ? err.message : 'This PDF could not be read'; paintShelf(); paintStatus(); });
          shots.push(shot);
          continue;
        }
        if (isAudioFile(file) && model.catalog.audio) {
          const name = file.name || 'audio';
          const shot = { id: nextShot++, kind: 'audio', name, size: file.size || 0, url: '', error: '' };
          shot.ready = prepareAudio(file);
          shot.ready.catch(err => { shot.error = err && err.message ? err.message : 'This audio could not be read'; paintShelf(); paintStatus(); });
          shots.push(shot);
          continue;
        }
        const shot = { id: nextShot++, kind: 'image', name: file.name || '', size: file.size || 0, url: URL.createObjectURL(file), error: '' };
        shot.ready = prepare(file);
        shot.ready.catch(() => { shot.error = 'This image could not be read'; paintShelf(); paintStatus(); });
        shots.push(shot);
      }
      paintShelf();
      paintStatus();
    }

    function attachBase64(items, sharedText) {
      const text = typeof sharedText === 'string' ? sharedText.trim() : '';
      if (text) {
        input.value = input.value.trim() ? input.value.replace(/\s+$/, '') + '\n' + text : text;
        grow();
        keepDraft();
      }
      const list = Array.isArray(items) ? items : [];
      const toConvert = [];
      let warnedOldPdf = false;
      for (const item of list) {
        if (!item || typeof item.data !== 'string' || !item.data) continue;
        const mediaType = String(item.mediaType || '').toLowerCase();
        const name = String(item.name || '');
        const isPdf = mediaType === 'application/pdf' || /\.pdf$/i.test(name);
        if (isPdf) {
          if (connected && hostRevision > 0 && hostRevision < HOST_DOCUMENTS) {
            if (!warnedOldPdf) {
              warnedOldPdf = true;
              model.add({ kind: 'note', tone: 'plain', text: 'Restart this session to attach PDFs: it was started by an older version.' });
              schedule();
            }
            continue;
          }
          const size = Math.floor(item.data.length * 3 / 4);
          const docName = name || 'document.pdf';
          const shot = { id: nextShot++, kind: 'document', name: docName, size, url: '', error: '' };
          if (size > MAX_PDF_BYTES) {
            shot.error = 'PDF is too large (max 20 MB)';
            shot.ready = Promise.reject(new Error(shot.error));
            shot.ready.catch(() => { });
          } else {
            shot.ready = Promise.resolve({ kind: 'document', mediaType: 'application/pdf', data: item.data, name: docName, size });
          }
          shots.push(shot);
        } else if (mediaType.startsWith('image/')) {
          try {
            const raw = atob(item.data);
            const bytes = new Uint8Array(raw.length);
            for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
            toConvert.push(new File([bytes], name || 'image.png', { type: mediaType }));
          } catch { }
        }
      }
      if (toConvert.length) attach(toConvert);
      else { paintShelf(); paintStatus(); }
      schedule();
    }

    function paintShelf() {
      shelf.textContent = '';
      shelf.hidden = shots.length === 0;
      for (const shot of shots) {
        const isFileCard = shot.kind === 'document' || shot.kind === 'audio';
        const chip = h('div', 'shot' + (isFileCard ? ' doc' : '') + (shot.error ? ' failed' : ''));
        if (isFileCard) {
          const card = h('div', 'doc-card');
          card.appendChild(h('span', 'doc-badge', shot.kind === 'audio' ? 'AUDIO' : 'PDF'));
          const meta = h('div', 'doc-meta');
          meta.appendChild(h('span', 'doc-name', shot.name || (shot.kind === 'audio' ? 'audio' : 'document.pdf')));
          const sizeLabel = formatFileSize(shot.size);
          if (sizeLabel) meta.appendChild(h('span', 'doc-size', sizeLabel));
          card.appendChild(meta);
          chip.appendChild(card);
        } else {
          const img = document.createElement('img');
          img.src = shot.url;
          img.alt = 'Image to send';
          chip.appendChild(img);
        }
        const remove = h('button', 'shot-remove', '×');
        remove.type = 'button';
        const rmLabel = shot.kind === 'document' ? 'Remove PDF' : shot.kind === 'audio' ? 'Remove audio' : 'Remove image';
        remove.setAttribute('aria-label', rmLabel);
        remove.title = rmLabel;
        remove.addEventListener('click', () => { shots = shots.filter(s => s !== shot); if (shot.url) URL.revokeObjectURL(shot.url); paintShelf(); paintStatus(); input.focus(); });
        chip.appendChild(remove);
        if (shot.error) chip.appendChild(h('span', 'shot-error', shot.error));
        shelf.appendChild(chip);
      }
    }

    // A paste that carries text is text, even when the clipboard also holds a picture of it (a copy from a document does that).
    // Pasted PDF files are always attached even when the OS also puts the filename in text/plain.
    addImage.addEventListener('click', () => picker.click());
    picker.addEventListener('change', () => {
      const files = Array.from(picker.files || []).filter(f => isImageFile(f) || isPdfFile(f) || (model.catalog.audio && isAudioFile(f)));
      picker.value = '';
      if (files.length) attach(files);
      if (!opts.touch) input.focus();
    });

    input.addEventListener('paste', ev => {
      const data = ev.clipboardData;
      if (!data) return;
      const rawFiles = data.files && data.files.length
        ? Array.from(data.files)
        : Array.from(data.items || []).map(i => i && i.kind === 'file' ? i.getAsFile() : null).filter(Boolean);
      const pdfs = rawFiles.filter(isPdfFile);
      const hasPlainText = Array.from(data.types || []).includes('text/plain');
      const imgs = hasPlainText ? [] : rawFiles.filter(isImageFile);
      const files = pdfs.concat(imgs);
      if (!files.length) return;
      ev.preventDefault();
      // A host from before images were handled would keep the whole image in its scrollback and lose the conversation to it.
      if (!hostTakesImages) { model.add({ kind: 'note', tone: 'plain', text: 'Restart this session to attach files: it was started by an older version.' }); schedule(); return; }
      attach(files);
    });

    // ---- the command menu ----

    // ---- a name for the session ----

    // Asked of the host, never sent as a message: the host names the session where its agent keeps names.
    function rename(name) {
      if (!name) {
        model.add({ kind: 'note', tone: 'plain', text: 'Give the session a name: /rename <name>' });
        schedule();
        return;
      }
      if (!ws || ws.readyState !== WebSocket.OPEN) return;
      ws.send(JSON.stringify({ type: 'rename', request: 'n' + nextAsk++, name }));
      setBox('');
      keepDraft();
      paintMenu();
      grow();
    }

    // ---- the agent's skills ----

    // The reload asked of the host and not yet answered, with the timer that gives up on it.
    let reloading = null;

    function endReload() {
      if (reloading) clearTimeout(reloading.timer);
      reloading = null;
    }

    function skills(what) {
      const agent = model.catalog.agent;
      if (what === 'reload') {
        if (!ws || ws.readyState !== WebSocket.OPEN || reloading) return;
        const request = 'c' + nextAsk++;
        // The host answers when the agent has said its commands again. One that never does is not waited on for ever.
        const timer = setTimeout(() => {
          if (!reloading || reloading.request !== request) return;
          reloading = null;
          model.add({ kind: 'note', tone: 'error', text: `${agent} did not answer the reload.` });
          schedule();
        }, 15000);
        reloading = { request, timer };
        ws.send(JSON.stringify({ type: 'commands', request }));
      } else {
        model.add({ kind: 'note', tone: 'plain', text: what === 'list' ? skillsNote(agent, model.catalog.commands)
          : 'Usage: /skills lists the skills and commands, /skills reload reads them again from disk.' });
      }
      setBox('');
      keepDraft();
      paintMenu();
      grow();
      schedule();
    }

    function gotCommands(msg) {
      if (!reloading || msg.request !== reloading.request) return;
      endReload();
      model.add(msg.ok ? { kind: 'note', tone: 'plain', text: reloadNote(msg) }
        : { kind: 'note', tone: 'error', text: String(msg.error || 'The skills were not reloaded.') });
    }

    function gotRenamed(msg) {
      model.add(msg.ok ? { kind: 'note', tone: 'plain', text: 'Renamed to “' + String(msg.name || '') + '”' }
        : { kind: 'note', tone: 'error', text: String(msg.error || 'The session was not renamed.') });
    }

    // ---- another conversation ----

    // The list is the host's: it reads the folder the session runs in. The message box is the filter while it is open.
    function openPicker() {
      if (!ws || ws.readyState !== WebSocket.OPEN) return;
      choosing = { request: 'p' + nextAsk++, sessions: null, active: 0 };
      ws.send(JSON.stringify({ type: 'sessions', request: choosing.request }));
      input.focus();
      setBox('');
      keepDraft();
      grow();
      paintMenu();
      paintStatus();
    }

    function closePicker() {
      if (!choosing) return;
      choosing = null;
      setBox('');
      grow();
      paintMenu();
      paintStatus();
    }

    function gotSessions(msg) {
      if (!choosing || msg.request !== choosing.request) return;
      choosing.sessions = Array.isArray(msg.sessions) ? msg.sessions : [];
      paintMenu();
    }

    function resume(session) {
      if (!ws || ws.readyState !== WebSocket.OPEN) return;
      ws.send(JSON.stringify({ type: 'resume', request: 'r' + nextAsk++, session: session.id }));
      resuming = session.id;
      closePicker();
    }

    // Not carried out: the host says why. A pick that did not come up is also a line in the conversation, which says it there.
    function notResumed(msg) {
      resuming = '';
      if (msg.request && msg.error) model.add({ kind: 'note', tone: 'error', text: String(msg.error) });
      paintStatus();
    }

    function paintPicker() {
      const shown = choosing.sessions ? filterSessions(choosing.sessions, input.value) : [];
      if (choosing.active >= shown.length) choosing.active = 0;
      menu.hidden = false;
      menu.textContent = '';
      menu.classList.add('resume');
      const head = h('div', 'resume-head');
      head.appendChild(h('span', 'resume-heading', 'Resume a conversation'));
      const close = h('button', 'resume-close', 'Close');
      close.type = 'button';
      close.addEventListener('mousedown', ev => ev.preventDefault());
      close.addEventListener('click', () => { input.focus(); closePicker(); });
      head.appendChild(close);
      menu.appendChild(head);
      if (!shown.length) {
        menu.appendChild(h('div', 'resume-empty', !choosing.sessions ? 'Looking for conversations…'
          : choosing.sessions.length ? 'Nothing matches.' : 'No other conversations in this folder.'));
        return;
      }
      const now = Date.now();
      shown.forEach((session, i) => {
        const row = h('button', 'slash-option resume-row' + (i === choosing.active ? ' active' : ''));
        row.type = 'button';
        row.tabIndex = -1;
        row.setAttribute('role', 'option');
        row.setAttribute('aria-selected', String(i === choosing.active));
        row.dataset.session = session.id;
        row.appendChild(h('span', 'resume-title', session.title || 'Untitled conversation'));
        const meta = h('span', 'resume-meta');
        if (session.live) meta.appendChild(h('span', 'resume-live', 'open in another session'));
        meta.appendChild(h('span', 'resume-when', ago(session.at, now)));
        row.appendChild(meta);
        row.title = session.title || '';
        row.addEventListener('mousedown', ev => ev.preventDefault());
        row.addEventListener('click', () => resume(session));
        menu.appendChild(row);
      });
      const active = menu.querySelector('.resume-row.active');
      if (active) active.scrollIntoView({ block: 'nearest' });
    }

    function pickerKey(ev) {
      if (!choosing || ev.isComposing) return false;
      const shown = choosing.sessions ? filterSessions(choosing.sessions, input.value) : [];
      if (ev.key === 'ArrowDown' && shown.length) choosing.active = (choosing.active + 1) % shown.length;
      else if (ev.key === 'ArrowUp' && shown.length) choosing.active = (choosing.active - 1 + shown.length) % shown.length;
      else if (ev.key === 'Enter' && !ev.shiftKey) { ev.preventDefault(); if (shown[choosing.active]) resume(shown[choosing.active]); return true; }
      else if (ev.key === 'Escape') { ev.preventDefault(); closePicker(); return true; }
      else return false;
      ev.preventDefault();
      paintMenu();
      return true;
    }

    function paintMenu() {
      if (choosing) { paintPicker(); return; }
      menu.classList.remove('resume');
      const query = commandQuery(input.value);
      menuItems = query === null || menuClosedFor === input.value ? [] : matchCommands(offeredCommands(model.catalog.commands, hostRevision, model.catalog.reload, canSwarmBoard(), canMcp(), model.catalog.fork, model.catalog.cd, model.catalog.btw), query);
      if (menuClosedFor !== null && menuClosedFor !== input.value) menuClosedFor = null;
      if (menuActive >= menuItems.length) menuActive = 0;
      menu.hidden = menuItems.length === 0;
      menu.textContent = '';
      menuItems.forEach((command, i) => {
        const option = h('button', 'slash-option' + (i === menuActive ? ' active' : ''));
        option.type = 'button';
        option.tabIndex = -1;
        option.setAttribute('role', 'option');
        option.setAttribute('aria-selected', String(i === menuActive));
        const lead = h('span', 'slash-lead');
        lead.appendChild(h('span', 'slash-name', '/' + command.name));
        if (command.hint) lead.appendChild(h('span', 'slash-hint', command.hint));
        option.appendChild(lead);
        option.appendChild(h('span', 'slash-description', command.description || ''));
        if (command.description) option.title = command.description;
        // The message box keeps the focus: the menu is steered from it.
        option.addEventListener('mousedown', ev => ev.preventDefault());
        option.addEventListener('click', () => choose(command, true));
        menu.appendChild(option);
      });
      const active = menu.children[menuActive];
      if (active) active.scrollIntoView({ block: 'nearest' });
    }

    // Tab completes the name; Enter runs a command that takes nothing more, and completes one that does.
    function choose(command, run) {
      if (run && (!command.hint || command.bare)) { input.value = '/' + command.name; submit(); return; }
      input.value = '/' + command.name + ' ';
      input.setSelectionRange(input.value.length, input.value.length);
      grow();
      paintMenu();
      paintStatus();
      input.focus();
    }

    function menuKey(ev) {
      if (menu.hidden || ev.isComposing) return false;
      if (ev.key === 'ArrowDown') menuActive = (menuActive + 1) % menuItems.length;
      else if (ev.key === 'ArrowUp') menuActive = (menuActive - 1 + menuItems.length) % menuItems.length;
      else if (ev.key === 'Tab' && !ev.shiftKey) { choose(menuItems[menuActive], false); ev.preventDefault(); return true; }
      else if (ev.key === 'Enter' && !ev.shiftKey) { choose(menuItems[menuActive], true); ev.preventDefault(); return true; }
      else if (ev.key === 'Escape') menuClosedFor = input.value;
      else return false;
      ev.preventDefault();
      paintMenu();
      return true;
    }

    input.addEventListener('input', () => {
      if (emptying) return;
      menuActive = 0;
      grow();
      // While a conversation is being picked the box is the filter, not a message being written.
      if (choosing) choosing.active = 0; else keepDraft();
      paintMenu();
      paintStatus();
    });
    input.addEventListener('keydown', ev => {
      if (canSwarmBoard() && isBoardShortcut(ev)) { ev.preventDefault(); ev.stopPropagation(); toggleBoard(); return; }
      if (pickerKey(ev)) return;
      if (menuKey(ev)) return;
      if (recallKey(ev)) return;
      // On a touch keyboard Return is a new line, as in any message box there; the button sends.
      if (ev.key === 'Enter' && !opts.touch && !ev.shiftKey && !ev.ctrlKey && !ev.altKey && !ev.isComposing) { ev.preventDefault(); submit(); }
      else if (ev.key === 'Escape') { ev.preventDefault(); interrupt(); }
    });
    input.addEventListener('focus', () => { if (opts.onFocus) opts.onFocus(); });
    // A tap on one of the menu's rows can take the focus for a moment on a touch screen: the menu closes only if the focus stays away.
    input.addEventListener('blur', () => setTimeout(() => {
      if (document.activeElement !== input && !menu.hidden && !choosing) { menuClosedFor = input.value; paintMenu(); }
    }, 250));
    // The message box keeps the focus through a press on the button, so the keyboard is never told it was left.
    action.addEventListener('mousedown', ev => ev.preventDefault());
    action.addEventListener('click', () => { input.focus(); if (action.classList.contains('stop')) interrupt(); else submit(); });
    el.addEventListener('keydown', ev => {
      if (canSwarmBoard() && isBoardShortcut(ev)) { ev.preventDefault(); ev.stopPropagation(); toggleBoard(); return; }
      if (mcpOpen && ev.key === 'Escape' && !ev.isComposing) {
        ev.preventDefault();
        ev.stopPropagation();
        if (mcpAdding) { mcpAdding = false; mcpFormErr.textContent = ''; renderMcp(); return; }
        closeMcp(true);
        return;
      }
      if (boardOpen && ev.key === 'Escape' && !ev.isComposing) {
        ev.preventDefault();
        ev.stopPropagation();
        if (document.activeElement === sbSearch && sbSearch.value) { sbSearch.value = ''; boardFilter.query = ''; renderBoardFeed(); return; }
        if (memberOpen) { closeMemberView(); return; }
        closeBoard(true);
        return;
      }
      // F13 to F16 move through the session list, as they do from a terminal pane.
      if (/^F1[3-6]$/.test(ev.key)) { post({ type: 'listKey', key: ev.key }); ev.preventDefault(); }
    });
    scroll.addEventListener('mousedown', () => { if (opts.onFocus) opts.onFocus(); });

    // ---- live swarm board overlay (/swarm board, Alt+S) ----

    const BOARD_POLL_MS = 1500;
    let boardOpen = false, boardTab = 'feed', boardTabPicked = false, boardSnap = null, boardEtag = '', boardTimer = 0, boardAbort = null, boardOffline = false;
    let boardFollow = true, showKilled = false, memberOpen = null, memberSnap = null, memberEtag = '', memberBackTab = 'members';
    const boardFilter = { channel: '', agent: '', mention: '', query: '' };
    const openedPosts = new Set(), openedMemberDetails = new Set();
    let knownFilterSig = '';

    function canSwarmBoard() {
      return Boolean(opts.boardUrl && (model.catalog.agent === 'Antigravity' || model.swarm));
    }

    const boardEl = h('section', 'swarm-board');
    boardEl.hidden = true;
    boardEl.tabIndex = -1;
    boardEl.setAttribute('role', 'dialog');
    boardEl.setAttribute('aria-label', 'Live swarm board');

    const sbHead = h('header', 'sb-head');
    const sbHeadInner = h('div', 'sb-inner');
    const sbTitleRow = h('div', 'sb-title-row');
    const sbTitle = h('h2', 'sb-title', 'Swarm');
    const sbLive = h('span', 'sb-live');
    sbLive.append(h('span', 'sb-live-dot'), h('span', 'sb-live-text', 'Watching'));
    const sbClose = h('button', 'sb-close', 'Close');
    sbClose.type = 'button';
    sbClose.title = opts.touch ? 'Close board' : 'Close board (Esc / Alt+S)';
    sbClose.addEventListener('click', () => closeBoard(true));
    sbTitleRow.append(sbTitle, sbLive, sbClose);

    const sbMeta = h('div', 'sb-meta');
    const sbTabs = h('nav', 'sb-tabs');
    sbTabs.setAttribute('role', 'tablist');
    sbTabs.setAttribute('aria-label', 'Swarm views');
    const mkTab = (key, label) => {
      const b = h('button', 'sb-tab');
      b.type = 'button';
      b.dataset.tab = key;
      b.setAttribute('role', 'tab');
      const name = h('span', 'sb-tab-name', label);
      const count = h('span', 'sb-tab-count');
      b.append(name, count);
      b.addEventListener('click', () => {
        boardTab = key;
        boardTabPicked = true;
        memberOpen = null;
        memberSnap = null;
        memberEtag = '';
        renderBoard();
      });
      return { btn: b, count };
    };
    const tabOverview = mkTab('overview', 'Overview');
    const tabFeed = mkTab('feed', 'Board');
    const tabMembers = mkTab('members', 'Members');
    tabOverview.btn.hidden = true;
    sbTabs.append(tabOverview.btn, tabFeed.btn, tabMembers.btn);
    sbHeadInner.append(sbTitleRow, sbMeta, sbTabs);
    sbHead.appendChild(sbHeadInner);

    const sbBody = h('div', 'sb-body');
    const sbInner = h('div', 'sb-inner');
    const sbEmpty = h('div', 'sb-empty');
    const sbOverviewEl = h('div', 'sb-overview');
    const sbFeedWrap = h('div', 'sb-feed-wrap');
    const sbMembersWrap = h('div', 'sb-members-wrap');
    const sbMemberView = h('div', 'sb-member-view');

    // Persistent feed toolbar so typing or opening a filter select never loses focus on live polls.
    const sbToolbar = h('div', 'sb-toolbar');
    const sbSearch = document.createElement('input');
    sbSearch.type = 'search';
    sbSearch.className = 'sb-search';
    sbSearch.placeholder = 'Search posts, @member, #seq…';
    sbSearch.setAttribute('aria-label', 'Search board posts');
    sbSearch.autocomplete = 'off';
    sbSearch.addEventListener('input', () => { boardFilter.query = sbSearch.value; renderBoardFeed(); });

    const sbFilters = h('div', 'sb-filters');
    const mkSelect = (label, allText, onChange) => {
      const s = document.createElement('select');
      s.className = 'sb-select';
      s.setAttribute('aria-label', label);
      s.title = label;
      const def = document.createElement('option');
      def.value = '';
      def.textContent = allText;
      s.appendChild(def);
      s.addEventListener('change', () => onChange(s.value));
      return s;
    };
    const sbFrom = mkSelect('Filter by poster', 'From anyone', v => { boardFilter.agent = v; renderBoardFeed(); });
    const sbTo = mkSelect('Filter by recipient', 'To anyone', v => { boardFilter.mention = v; renderBoardFeed(); });
    const sbChannel = mkSelect('Filter by channel', 'All channels', v => { boardFilter.channel = v; renderBoardFeed(); });
    sbChannel.hidden = true;
    const sbFollowBtn = h('button', 'sb-toggle on', 'Follow');
    sbFollowBtn.type = 'button';
    sbFollowBtn.setAttribute('aria-pressed', 'true');
    sbFollowBtn.title = 'Keep the newest post in view';
    sbFollowBtn.addEventListener('click', () => {
      boardFollow = !boardFollow;
      syncFollowUi();
      if (boardFollow) { sbBody.scrollTop = sbBody.scrollHeight; sbJump.hidden = true; }
    });
    sbFilters.append(sbFrom, sbTo, sbChannel, sbFollowBtn);
    sbToolbar.append(sbSearch, sbFilters);

    const sbFeed = h('div', 'sb-feed');
    sbFeedWrap.append(sbToolbar, sbFeed);

    const sbJump = h('button', 'sb-jump', 'Latest');
    sbJump.type = 'button';
    sbJump.hidden = true;
    sbJump.addEventListener('click', () => {
      boardFollow = true;
      syncFollowUi();
      sbBody.scrollTop = sbBody.scrollHeight;
      sbJump.hidden = true;
    });

    sbInner.append(sbEmpty, sbOverviewEl, sbFeedWrap, sbMembersWrap, sbMemberView);
    sbBody.appendChild(sbInner);
    boardEl.append(sbHead, sbBody, sbJump);
    el.appendChild(boardEl);

    sbBody.addEventListener('scroll', () => {
      if (!boardOpen || memberOpen || boardTab !== 'feed') { sbJump.hidden = true; return; }
      const below = sbBody.scrollHeight - sbBody.scrollTop - sbBody.clientHeight;
      if (below > 140) {
        if (boardFollow) { boardFollow = false; syncFollowUi(); }
        sbJump.hidden = false;
      } else {
        sbJump.hidden = true;
      }
    }, { passive: true });

    function syncFollowUi() {
      sbFollowBtn.classList.toggle('on', boardFollow);
      sbFollowBtn.setAttribute('aria-pressed', String(boardFollow));
    }

    function openBoard(options) {
      if (!opts.boardUrl) return;
      const ch = options && typeof options.channel === 'string' ? options.channel.trim() : '';
      if (ch) {
        boardFilter.channel = ch;
        sbChannel.value = ch;
        boardTab = 'feed';
        boardTabPicked = true;
      }
      if (!boardOpen) {
        if (mcpOpen) closeMcp(false);
        boardOpen = true;
        boardEl.hidden = false;
        el.classList.add('board-open');
      }
      memberOpen = null;
      memberSnap = null;
      memberEtag = '';
      renderBoard();
      if (!opts.touch) boardEl.focus({ preventScroll: true });
      pollBoardNow();
    }

    function closeBoard(restoreFocus) {
      if (!boardOpen) return;
      boardOpen = false;
      boardEl.hidden = true;
      if (!mcpOpen) el.classList.remove('board-open');
      sbJump.hidden = true;
      stopBoardPoll();
      if (restoreFocus && !opts.touch && !input.disabled) input.focus({ preventScroll: true });
    }

    function toggleBoard() {
      if (boardOpen) closeBoard(true); else openBoard();
    }

    function openMemberView(member, fromTab) {
      if (!opts.memberUrl || !member || !member.conversation) return;
      memberBackTab = fromTab || boardTab || 'members';
      memberOpen = { name: member.name, conversation: member.conversation, role: member.role || '' };
      memberSnap = null;
      memberEtag = '';
      openedMemberDetails.clear();
      renderBoard();
      if (!opts.touch) boardEl.focus({ preventScroll: true });
      pollBoardNow();
    }

    function closeMemberView() {
      memberOpen = null;
      memberSnap = null;
      memberEtag = '';
      boardTab = memberBackTab || 'members';
      renderBoard();
      if (!opts.touch) boardEl.focus({ preventScroll: true });
      pollBoardNow();
    }

    function stopBoardPoll() {
      if (boardTimer) { clearTimeout(boardTimer); boardTimer = 0; }
      if (boardAbort) { try { boardAbort.abort(); } catch { } boardAbort = null; }
    }

    function scheduleBoardPoll() {
      if (!boardOpen || disposed) return;
      if (boardTimer) clearTimeout(boardTimer);
      boardTimer = setTimeout(() => { boardTimer = 0; pollBoardNow(); }, BOARD_POLL_MS);
    }

    async function pollBoardNow() {
      if (!boardOpen || disposed || !opts.boardUrl) return;
      if (document.hidden || away()) { scheduleBoardPoll(); return; }
      if (boardTimer) { clearTimeout(boardTimer); boardTimer = 0; }
      if (boardAbort) { try { boardAbort.abort(); } catch { } }
      const ac = new AbortController();
      boardAbort = ac;
      try {
        if (memberOpen && opts.memberUrl) {
          const url = opts.memberUrl(sessionId, memberOpen.conversation, memberEtag);
          const res = await fetch(url, { cache: 'no-store', signal: ac.signal });
          if (ac.signal.aborted || !boardOpen || !memberOpen) return;
          if (!res.ok) {
            boardOffline = res.status >= 500;
            if (res.status === 404) { memberSnap = { missing: true }; renderBoard(); }
          } else {
            boardOffline = false;
            const data = await res.json();
            if (!data.unchanged) {
              memberEtag = String(data.etag || '');
              memberSnap = data;
              renderBoard();
            }
          }
        } else {
          const url = opts.boardUrl(sessionId, boardEtag);
          const res = await fetch(url, { cache: 'no-store', signal: ac.signal });
          if (ac.signal.aborted || !boardOpen) return;
          if (!res.ok) {
            boardOffline = true;
            syncBoardHeader();
          } else {
            boardOffline = false;
            const data = await res.json();
            if (!data.unchanged) {
              boardEtag = String(data.etag || '');
              const firstPlan = !boardSnap && data.exists && data.plan && !boardTabPicked;
              boardSnap = data;
              if (firstPlan) boardTab = 'overview';
              renderBoard();
            } else {
              syncBoardHeader();
            }
          }
        }
      } catch (err) {
        if (err && err.name === 'AbortError') return;
        boardOffline = true;
        syncBoardHeader();
      } finally {
        if (boardAbort === ac) boardAbort = null;
        scheduleBoardPoll();
      }
    }

    function onBoardVisibility() {
      if (!document.hidden && boardOpen && !away()) pollBoardNow();
    }
    document.addEventListener('visibilitychange', onBoardVisibility);

    function resetBoardForSession(nextSession) {
      const s = String(nextSession || '');
      if (s === sessionId) return;
      sessionId = s;
      boardSnap = null;
      boardEtag = '';
      memberOpen = null;
      memberSnap = null;
      memberEtag = '';
      knownFilterSig = '';
      openedPosts.clear();
      openedMemberDetails.clear();
      if (boardOpen) { renderBoard(); pollBoardNow(); }
    }

    function syncBoardHeader() {
      const snap = boardSnap;
      const ended = model.ended !== null;
      const liveText = sbLive.querySelector('.sb-live-text');
      if (boardOffline) { sbLive.dataset.mode = 'offline'; liveText.textContent = 'Reconnecting'; }
      else if (!snap || !snap.exists) { sbLive.dataset.mode = 'watching'; liveText.textContent = 'Watching'; }
      else if (ended) { sbLive.dataset.mode = 'ended'; liveText.textContent = 'Ended'; }
      else { sbLive.dataset.mode = 'live'; liveText.textContent = 'Live'; }

      if (!snap || !snap.exists) {
        sbTitle.textContent = 'Swarm';
        sbMeta.textContent = '';
        sbTabs.hidden = true;
        return;
      }
      sbTitle.textContent = snap.title || 'Swarm';
      const members = Array.isArray(snap.members) ? snap.members : [];
      const workers = members.filter(m => m.role !== 'coordinator');
      const live = workers.filter(m => !m.killed);
      const working = ended ? 0 : live.filter(m => m.state === 'working').length;
      const waiting = ended ? 0 : live.filter(m => m.state === 'waiting').length;
      const killed = workers.filter(m => m.killed).length;
      const failed = ended ? 0 : members.filter(m => !m.killed && m.failed).length;
      const parts = [];
      if (working) parts.push(`${working} working`);
      if (waiting) parts.push(`${waiting} waiting`);
      if (failed) parts.push(`${failed} failed`);
      if (killed) parts.push(`${killed} stopped`);
      const postTotal = Number(snap.totalPosts ?? (snap.posts || []).length) || 0;
      parts.push(postTotal === 1 ? '1 post' : `${postTotal} posts`);
      sbMeta.textContent = parts.join(' · ');

      sbTabs.hidden = !!memberOpen;
      const hasPlan = !!(snap.plan && (snap.plan.goal || (snap.plan.threads && snap.plan.threads.length)));
      tabOverview.btn.hidden = !hasPlan;
      if (!hasPlan && boardTab === 'overview') boardTab = 'feed';
      tabFeed.count.textContent = postTotal ? String(postTotal) : '';
      const liveAll = members.filter(m => !m.killed);
      tabMembers.count.textContent = liveAll.length ? String(liveAll.length) : String(members.length || '');
      for (const [key, t] of [['overview', tabOverview], ['feed', tabFeed], ['members', tabMembers]]) {
        const active = !memberOpen && boardTab === key;
        t.btn.classList.toggle('active', active);
        t.btn.setAttribute('aria-selected', String(active));
      }
    }

    function syncFilterOptions(snap) {
      const members = (snap.members || []).map(m => m.name).filter(Boolean);
      const channels = (snap.channels || ['main']).filter(Boolean);
      const sig = members.join('\0') + '\x01' + channels.join('\0');
      if (sig === knownFilterSig) return;
      knownFilterSig = sig;
      const refill = (sel, allText, values, current) => {
        sel.textContent = '';
        const def = document.createElement('option');
        def.value = '';
        def.textContent = allText;
        sel.appendChild(def);
        for (const v of values) {
          const opt = document.createElement('option');
          opt.value = v;
          opt.textContent = sel === sbChannel ? '#' + v : v;
          sel.appendChild(opt);
        }
        sel.value = values.includes(current) ? current : '';
      };
      refill(sbFrom, 'From anyone', members, boardFilter.agent);
      refill(sbTo, 'To anyone', members, boardFilter.mention);
      refill(sbChannel, 'All channels', channels, boardFilter.channel);
      sbChannel.hidden = channels.length <= 1;
    }

    function linkSeqCitations(container, validSeqs) {
      if (!validSeqs.size) return;
      const walker = document.createTreeWalker(container, NodeFilter.SHOW_TEXT);
      const edits = [];
      for (let n; (n = walker.nextNode());) {
        const p = n.parentElement;
        if (!p || p.closest('code, pre, a, button')) continue;
        if (/#\d+/.test(n.nodeValue || '')) edits.push(n);
      }
      const re = /(^|[\s([{(])#(\d+)\b/g;
      for (const node of edits) {
        const text = node.nodeValue || '';
        re.lastIndex = 0;
        let last = 0, changed = false;
        const frag = document.createDocumentFragment();
        for (let m; (m = re.exec(text));) {
          const num = Number(m[2]);
          if (!validSeqs.has(num)) continue;
          changed = true;
          const prefixEnd = m.index + m[1].length;
          if (prefixEnd > last) frag.appendChild(document.createTextNode(text.slice(last, prefixEnd)));
          const btn = h('button', 'sb-seq-link', '#' + num);
          btn.type = 'button';
          btn.dataset.jump = String(num);
          btn.addEventListener('click', () => jumpToSeq(num));
          frag.appendChild(btn);
          last = prefixEnd + 1 + m[2].length;
        }
        if (changed) {
          if (last < text.length) frag.appendChild(document.createTextNode(text.slice(last)));
          node.replaceWith(frag);
        }
      }
    }

    function jumpToSeq(seqNum) {
      let target = sbFeed.querySelector(`.sb-post[data-seq="${seqNum}"]`);
      if (!target && (boardFilter.query || boardFilter.agent || boardFilter.mention || boardFilter.channel)) {
        boardFilter.query = boardFilter.agent = boardFilter.mention = boardFilter.channel = '';
        sbSearch.value = sbFrom.value = sbTo.value = sbChannel.value = '';
        renderBoardFeed();
        target = sbFeed.querySelector(`.sb-post[data-seq="${seqNum}"]`);
      }
      if (!target) return;
      boardFollow = false;
      syncFollowUi();
      target.scrollIntoView({ behavior: 'smooth', block: 'center' });
      target.classList.remove('sb-flash');
      void target.offsetWidth;
      target.classList.add('sb-flash');
      setTimeout(() => target.classList.remove('sb-flash'), 1200);
    }

    function renderBoardOverview() {
      sbOverviewEl.textContent = '';
      const ended = model.ended !== null;
      const ov = boardOverview(boardSnap, ended);
      if (ov.goal) {
        const card = h('div', 'sb-goal');
        const top = h('div', 'sb-goal-head');
        top.appendChild(h('div', 'sb-goal-title', ov.goal.title || 'Swarm goal'));
        if (ov.tasksTotal > 0)
          top.appendChild(h('span', 'sb-goal-stat', `${ov.tasksDone} of ${ov.tasksTotal} tasks done`));
        card.appendChild(top);
        if (ov.goal.line) card.appendChild(h('div', 'sb-goal-line', ov.goal.line));
        if (ov.tasksTotal > 0) {
          const track = h('div', 'sb-progress');
          const fill = h('div', 'sb-progress-fill');
          fill.style.width = Math.round((ov.tasksDone / ov.tasksTotal) * 100) + '%';
          if (ov.tasksDone === ov.tasksTotal) fill.classList.add('done');
          track.appendChild(fill);
          card.appendChild(track);
        }
        sbOverviewEl.appendChild(card);
      }

      if (ov.failedMembers.length) {
        const box = h('div', 'sb-alerts');
        for (const m of ov.failedMembers) {
          const row = h('div', 'sb-alert');
          const info = h('div', 'sb-alert-info');
          info.append(h('span', 'sb-alert-name', m.name), h('span', 'sb-alert-kind', m.failKind === 'quota' ? 'quota' : 'error'));
          if (m.failText) info.appendChild(h('div', 'sb-alert-detail', m.failText));
          row.appendChild(info);
          if (opts.memberUrl && m.conversation) {
            const btn = h('button', 'sb-inspect', 'Inspect');
            btn.type = 'button';
            btn.addEventListener('click', () => openMemberView(m, 'overview'));
            row.appendChild(btn);
          }
          box.appendChild(row);
        }
        sbOverviewEl.appendChild(box);
      }

      for (const th of ov.threads) {
        const card = h('div', 'sb-thread');
        const head = h('div', 'sb-thread-head');
        head.appendChild(h('div', 'sb-thread-title', th.title || th.id || 'Workstream'));
        if (th.total) head.appendChild(h('span', 'sb-thread-count', `${th.done}/${th.total} done`));
        card.appendChild(head);
        if (th.goal) card.appendChild(h('div', 'sb-thread-goal', th.goal));
        const list = h('div', 'sb-task-list');
        for (const r of th.rows) {
          const row = h(r.member && opts.memberUrl ? 'button' : 'div', 'sb-task');
          if (row.tagName === 'BUTTON') {
            row.type = 'button';
            row.addEventListener('click', () => openMemberView(r.member, 'overview'));
          }
          row.dataset.state = r.state;
          const main = h('div', 'sb-task-main');
          main.append(h('span', 'sb-dot'), h('span', 'sb-task-name', r.name), h('span', 'sb-task-state', r.state));
          row.appendChild(main);
          if (r.description) row.appendChild(h('div', 'sb-task-desc', r.description));
          if (r.activity) row.appendChild(h('div', 'sb-task-activity', r.activity));
          list.appendChild(row);
        }
        card.appendChild(list);
        sbOverviewEl.appendChild(card);
      }

      if (ov.otherMembers.length) {
        const card = h('div', 'sb-thread');
        const head = h('div', 'sb-thread-head');
        head.appendChild(h('div', 'sb-thread-title', 'Other members'));
        card.appendChild(head);
        const list = h('div', 'sb-task-list');
        for (const m of ov.otherMembers) {
          const st = boardMemberState(m, ended);
          const row = h(opts.memberUrl && m.conversation ? 'button' : 'div', 'sb-task');
          if (row.tagName === 'BUTTON') {
            row.type = 'button';
            row.addEventListener('click', () => openMemberView(m, 'overview'));
          }
          row.dataset.state = st;
          const main = h('div', 'sb-task-main');
          main.append(h('span', 'sb-dot'), h('span', 'sb-task-name', m.name), h('span', 'sb-task-state', st));
          row.appendChild(main);
          if (!ended && m.state === 'working' && m.activity) row.appendChild(h('div', 'sb-task-activity', m.activity));
          list.appendChild(row);
        }
        card.appendChild(list);
        sbOverviewEl.appendChild(card);
      }
    }

    function renderBoardFeed() {
      if (!boardSnap || !boardSnap.exists) return;
      syncFilterOptions(boardSnap);
      const stick = boardFollow;
      const posts = Array.isArray(boardSnap.posts) ? boardSnap.posts : [];
      const shown = filterBoardPosts(posts, boardFilter);
      const validSeqs = new Set(posts.map(p => Number(p.seq)));
      const nowMs = now();

      sbFeed.textContent = '';
      if (boardSnap.omittedPosts > 0) {
        sbFeed.appendChild(h('div', 'sb-note', `Showing the newest ${posts.length} of ${boardSnap.totalPosts} posts.`));
      }
      if (!shown.length) {
        const emptyBoxEl = h('div', 'sb-empty-inline');
        const hasFilter = !!(boardFilter.query || boardFilter.agent || boardFilter.mention || boardFilter.channel);
        emptyBoxEl.appendChild(h('div', 'sb-note', hasFilter ? 'No posts match the current filters.' : 'No board posts yet.'));
        if (hasFilter) {
          const clear = h('button', '', 'Clear filters');
          clear.type = 'button';
          clear.addEventListener('click', () => {
            boardFilter.query = boardFilter.agent = boardFilter.mention = boardFilter.channel = '';
            sbSearch.value = sbFrom.value = sbTo.value = sbChannel.value = '';
            renderBoardFeed();
          });
          emptyBoxEl.appendChild(clear);
        }
        sbFeed.appendChild(emptyBoxEl);
        return;
      }

      for (const p of shown) {
        const card = h('article', 'sb-post');
        card.dataset.seq = String(p.seq);
        const head = h('div', 'sb-post-head');
        head.appendChild(h('span', 'sb-post-agent', p.agent || 'unnamed'));
        if (p.channel && p.channel !== 'main') head.appendChild(h('span', 'sb-pill', '#' + p.channel));
        const toList = p.all ? ['@all'] : (Array.isArray(p.mentions) ? p.mentions.map(m => '@' + m) : []);
        if (toList.length) head.appendChild(h('span', 'sb-post-to', '→ ' + toList.join(' ')));
        head.appendChild(h('span', 'sb-post-seq', '#' + p.seq));
        const at = p.timestamp ? Date.parse(p.timestamp) : NaN;
        if (Number.isFinite(at)) {
          const when = h('span', 'sb-post-time', timeLabel(at, nowMs));
          when.title = fullTime(at);
          head.appendChild(when);
        }
        card.appendChild(head);

        const body = h('div', 'md sb-post-body');
        body.innerHTML = markdown(p.text || '', !opts.touch);
        decorate(body, true);
        linkSeqCitations(body, validSeqs);
        if (!postFolds(p.text || '')) {
          card.appendChild(body);
        } else {
          const fold = h('details', 'post-fold');
          if (openedPosts.has(p.seq)) fold.open = true;
          fold.addEventListener('toggle', () => { if (fold.open) openedPosts.add(p.seq); else openedPosts.delete(p.seq); });
          const summary = h('summary');
          summary.append(h('span', 'post-gist', thoughtGist(p.text || '')), h('span', 'post-more'));
          fold.append(summary, body);
          card.appendChild(fold);
        }
        sbFeed.appendChild(card);
      }

      if (stick) {
        sbBody.scrollTop = sbBody.scrollHeight;
        sbJump.hidden = true;
      }
    }

    function renderBoardMembers() {
      sbMembersWrap.textContent = '';
      const ended = model.ended !== null;
      const all = Array.isArray(boardSnap.members) ? boardSnap.members : [];
      const killedCount = all.filter(m => m.killed || m.state === 'killed').length;
      if (killedCount > 0) {
        const bar = h('div', 'sb-members-bar');
        const toggle = h('button', 'sb-toggle' + (showKilled ? ' on' : ''), `${showKilled ? 'Hide' : 'Show'} stopped (${killedCount})`);
        toggle.type = 'button';
        toggle.setAttribute('aria-pressed', String(showKilled));
        toggle.addEventListener('click', () => { showKilled = !showKilled; renderBoardMembers(); });
        bar.appendChild(toggle);
        sbMembersWrap.appendChild(bar);
      }

      const shown = sortBoardMembers(all, showKilled);
      if (!shown.length) {
        sbMembersWrap.appendChild(h('div', 'sb-note', 'No active members.'));
        return;
      }
      const list = h('div', 'sb-members');
      for (const m of shown) {
        const st = boardMemberState(m, ended);
        const card = h('div', 'sb-member');
        card.dataset.state = st;
        const top = h('div', 'sb-member-top');
        top.append(h('span', 'sb-dot'), h('span', 'sb-member-name', m.name));
        if (m.role && m.role !== 'worker') top.appendChild(h('span', 'sb-pill', m.role));
        if (m.workspaceMode && m.workspaceMode !== 'inherit') top.appendChild(h('span', 'sb-pill', m.workspaceMode));
        if (m.model) top.appendChild(h('span', 'sb-member-model', shortModel(m.model)));
        if (opts.memberUrl && m.conversation) {
          const btn = h('button', 'sb-inspect', 'Inspect');
          btn.type = 'button';
          btn.addEventListener('click', () => openMemberView(m, 'members'));
          top.appendChild(btn);
        }
        card.appendChild(top);

        const stats = h('div', 'sb-member-meta');
        const parts = [
          st === 'quota' ? 'quota error' : st === 'failed' ? 'last step failed' : st,
          m.steps === 1 ? '1 step' : `${m.steps || 0} steps`,
          m.posts === 1 ? '1 post' : `${m.posts || 0} posts`,
        ];
        if (!ended && !m.killed && m.unread > 0) parts.push(`${m.unread} unread`);
        stats.textContent = parts.join(' · ');
        card.appendChild(stats);

        if (!ended && !m.killed && m.state === 'working' && m.activity) {
          const act = h('div', 'sb-member-activity', m.activity);
          act.title = m.activity;
          card.appendChild(act);
        }
        if (!ended && !m.killed && m.failed && m.failText) {
          card.appendChild(h('div', 'sb-member-error', m.failText));
        }
        list.appendChild(card);
      }
      sbMembersWrap.appendChild(list);
    }

    function renderMemberTranscript() {
      const stick = sbBody.scrollHeight - sbBody.scrollTop - sbBody.clientHeight < 80;
      sbMemberView.textContent = '';
      const bar = h('div', 'sb-subhead');
      const back = h('button', 'sb-back', '← Back');
      back.type = 'button';
      back.title = opts.touch ? 'Back to board' : 'Back to board (Esc)';
      back.addEventListener('click', () => closeMemberView());
      const info = h('div', 'sb-sub-info');
      const m = (memberSnap && memberSnap.member) || memberOpen;
      const ended = model.ended !== null;
      const st = memberSnap && memberSnap.member ? boardMemberState(memberSnap.member, ended) : '';
      const line1 = h('div', 'sb-sub-title');
      line1.appendChild(h('span', 'sb-member-name', m.name));
      if (m.role && m.role !== 'worker') line1.appendChild(h('span', 'sb-pill', m.role));
      if (st) {
        const sEl = h('span', 'sb-sub-state', st);
        sEl.dataset.state = st;
        line1.appendChild(sEl);
      }
      info.appendChild(line1);
      const subParts = ['read-only'];
      if (m.model) subParts.push(shortModel(m.model));
      if (memberSnap && typeof memberSnap.totalSteps === 'number')
        subParts.push(memberSnap.shownSteps < memberSnap.totalSteps ? `latest ${memberSnap.shownSteps} of ${memberSnap.totalSteps} steps` : `${memberSnap.totalSteps} steps`);
      info.appendChild(h('div', 'sb-sub-meta', subParts.join(' · ')));
      bar.append(back, info);
      sbMemberView.appendChild(bar);

      if (!memberSnap) { sbMemberView.appendChild(h('div', 'sb-note', 'Loading transcript…')); return; }
      if (memberSnap.missing) { sbMemberView.appendChild(h('div', 'sb-note', 'Member transcript not found.')); return; }
      const items = Array.isArray(memberSnap.items) ? memberSnap.items : [];
      if (!items.length) { sbMemberView.appendChild(h('div', 'sb-note', 'No transcript steps yet.')); return; }

      const list = h('div', 'sb-steps');
      for (let idx = 0; idx < items.length; idx++) {
        const it = items[idx];
        const keyBase = `${it.index ?? idx}`;
        if (it.kind === 'user' || it.kind === 'system') {
          const box = h('div', 'sb-step-in');
          const label = it.kind === 'user' ? 'Prompt' : 'System';
          if (postFolds(it.text || '')) {
            const det = h('details', 'post-fold');
            const dk = 'in:' + keyBase;
            if (openedMemberDetails.has(dk)) det.open = true;
            det.addEventListener('toggle', () => { if (det.open) openedMemberDetails.add(dk); else openedMemberDetails.delete(dk); });
            const sum = h('summary');
            sum.append(h('span', 'sb-step-tag', label), h('span', 'post-gist', thoughtGist(it.text || '')), h('span', 'post-more'));
            const pre = h('div', 'sb-step-text', it.text || '');
            det.append(sum, pre);
            box.appendChild(det);
          } else {
            box.append(h('div', 'sb-step-tag', label), h('div', 'sb-step-text', it.text || ''));
          }
          list.appendChild(box);
        } else if (it.kind === 'error') {
          list.appendChild(h('div', 'note error', it.text || 'Error'));
        } else if (it.kind === 'planner') {
          if (it.thinking) {
            const det = h('details', 'thinking');
            const dk = 'th:' + keyBase;
            if (openedMemberDetails.has(dk)) det.open = true;
            det.addEventListener('toggle', () => { if (det.open) openedMemberDetails.add(dk); else openedMemberDetails.delete(dk); });
            const sum = h('summary');
            sum.append(h('span', 'thinking-word', 'Thinking'), h('span', 'thinking-gist', it.gist || thoughtGist(it.thinking)));
            det.append(sum, h('div', 'thinking-body', it.thinking));
            list.appendChild(det);
          }
          for (let ci = 0; ci < (it.calls || []).length; ci++) {
            const c = it.calls[ci];
            const det = h('details', 'tool');
            const dk = `tc:${keyBase}:${ci}`;
            if (openedMemberDetails.has(dk)) det.open = true;
            det.addEventListener('toggle', () => { if (det.open) openedMemberDetails.add(dk); else openedMemberDetails.delete(dk); });
            if (c.status === 'ERROR') det.dataset.state = 'failed';
            const sum = h('summary');
            sum.append(h('span', 'tool-name', c.name || 'tool'), h('span', 'tool-brief plain', c.brief || ''));
            if (c.status && c.status !== 'DONE') sum.appendChild(h('span', 'tool-state', c.status.toLowerCase()));
            const body = h('div', 'tool-body');
            if (c.args) body.appendChild(h('pre', '', c.args));
            if (c.output) body.appendChild(h('pre', c.status === 'ERROR' ? 'error' : '', c.output));
            if (!c.args && !c.output) body.appendChild(h('div', 'tool-verdict', c.status || 'No output recorded'));
            det.append(sum, body);
            list.appendChild(det);
          }
          if (it.content) {
            const msg = h('div', 'msg md');
            msg.innerHTML = markdown(it.content, !opts.touch);
            decorate(msg, true);
            list.appendChild(msg);
          }
        }
      }
      sbMemberView.appendChild(list);
      if (stick) sbBody.scrollTop = sbBody.scrollHeight;
    }

    function renderBoard() {
      if (!boardOpen) return;
      syncBoardHeader();
      const hasSwarm = !!(boardSnap && boardSnap.exists);
      sbEmpty.hidden = hasSwarm || !!memberOpen;
      sbOverviewEl.hidden = !hasSwarm || !!memberOpen || boardTab !== 'overview';
      sbFeedWrap.hidden = !hasSwarm || !!memberOpen || boardTab !== 'feed';
      sbMembersWrap.hidden = !hasSwarm || !!memberOpen || boardTab !== 'members';
      sbMemberView.hidden = !memberOpen;
      if (memberOpen || boardTab !== 'feed') sbJump.hidden = true;

      if (memberOpen) { renderMemberTranscript(); return; }
      if (!hasSwarm) {
        sbEmpty.textContent = '';
        sbEmpty.append(
          h('div', 'sb-empty-title', boardSnap ? 'No swarm in this conversation' : 'Looking for this conversation’s swarm…'),
          h('div', 'sb-empty-body', boardSnap ? 'Start one with /swarm <task>. Watching for a swarm…' : ''),
        );
        return;
      }
      if (boardTab === 'overview') renderBoardOverview();
      else if (boardTab === 'feed') renderBoardFeed();
      else if (boardTab === 'members') renderBoardMembers();
      if (!opts.touch && !el.contains(document.activeElement)) boardEl.focus({ preventScroll: true });
    }

    // ---- MCP server manager overlay (/mcp) ----

    let mcpOpen = false, mcpLoading = false, mcpBusy = false, mcpSnap = null, mcpError = '', mcpDirty = false, mcpAuthLaunched = '', mcpAdding = false, mcpConfirmRemove = '', mcpAbort = null;
    const openedMcpTools = new Set(), mcpToolFilters = new Map(), mcpWaiters = new Map();

    function isLiveMcp() {
      return Boolean(model.catalog.mcp && !(opts.mcpUrl && model.catalog.agent === 'Antigravity'));
    }

    function canMcp() {
      return Boolean((opts.mcpUrl && model.catalog.agent === 'Antigravity') || model.catalog.mcp);
    }

    function sendLiveMcp(payload) {
      return new Promise((resolve, reject) => {
        if (!ws || ws.readyState !== WebSocket.OPEN) { reject(new Error('Not connected to session host.')); return; }
        const request = 'm' + nextAsk++;
        const timer = setTimeout(() => {
          if (mcpWaiters.delete(request)) reject(new Error(`${model.catalog.agent} did not answer the MCP request.`));
        }, 15000);
        mcpWaiters.set(request, { resolve, reject, timer });
        ws.send(JSON.stringify(Object.assign({ type: 'mcp', request }, payload)));
      });
    }

    function gotMcp(msg) {
      const waiter = mcpWaiters.get(msg.request);
      if (!waiter) return;
      mcpWaiters.delete(msg.request);
      clearTimeout(waiter.timer);
      if (msg.ok) waiter.resolve(msg);
      else waiter.reject(new Error(msg.error || 'MCP request failed.'));
    }

    const mcpEl = h('section', 'mcp-panel');
    mcpEl.hidden = true;
    mcpEl.tabIndex = -1;
    mcpEl.setAttribute('role', 'dialog');
    mcpEl.setAttribute('aria-label', 'Antigravity MCP servers');

    const mcpHead = h('header', 'mcp-head');
    const mcpHeadInner = h('div', 'sb-inner');
    const mcpTitleRow = h('div', 'sb-title-row');
    const mcpTitle = h('h2', 'sb-title', 'MCP Servers');
    const mcpStatePill = h('span', 'sb-live');
    const mcpStateDot = h('span', 'sb-live-dot');
    const mcpStateText = h('span', 'sb-live-text', '');
    mcpStatePill.append(mcpStateDot, mcpStateText);

    const mcpHeadActions = h('div', 'mcp-head-actions');
    const mcpRefreshBtn = h('button', 'mcp-btn', 'Refresh');
    mcpRefreshBtn.type = 'button';
    mcpRefreshBtn.addEventListener('click', () => loadMcp(true));
    const mcpAddBtn = h('button', 'mcp-btn', '+ Add');
    mcpAddBtn.type = 'button';
    mcpAddBtn.addEventListener('click', () => {
      mcpAdding = !mcpAdding;
      mcpFormErr.textContent = '';
      renderMcp();
      if (mcpAdding) mcpNameIn.focus({ preventScroll: true });
    });
    const mcpReconnectBtn = h('button', 'mcp-btn mcp-reconnect', 'Reconnect');
    mcpReconnectBtn.type = 'button';
    mcpReconnectBtn.hidden = !opts.canReconnectHost;
    mcpReconnectBtn.title = 'Restart this Antigravity session to reload MCP configs and OAuth tokens';
    mcpReconnectBtn.addEventListener('click', () => triggerMcpReconnect());
    const mcpCloseBtn = h('button', 'sb-close', 'Close');
    mcpCloseBtn.type = 'button';
    mcpCloseBtn.title = opts.touch ? 'Close MCP manager' : 'Close MCP manager (Esc)';
    mcpCloseBtn.addEventListener('click', () => closeMcp(true));
    mcpHeadActions.append(mcpRefreshBtn, mcpAddBtn, mcpReconnectBtn, mcpCloseBtn);
    mcpTitleRow.append(mcpTitle, mcpStatePill, mcpHeadActions);

    const mcpMeta = h('div', 'mcp-meta');
    mcpHeadInner.append(mcpTitleRow, mcpMeta);
    mcpHead.appendChild(mcpHeadInner);

    const mcpBody = h('div', 'sb-body');
    const mcpInner = h('div', 'sb-inner mcp-content');

    const mcpBanner = h('div', 'mcp-banner');
    mcpBanner.hidden = true;
    const mcpErrorBar = h('div', 'mcp-error');
    mcpErrorBar.hidden = true;

    const mcpForm = h('form', 'mcp-add-form');
    mcpForm.hidden = true;
    const mcpFormTitle = h('div', 'mcp-form-title', 'Add MCP server');
    const mcpFormGrid = h('div', 'mcp-form-grid');
    const mkField = (labelText, control, cls = '') => {
      const wrap = h('label', 'mcp-field' + (cls ? ' ' + cls : ''));
      wrap.append(h('span', 'mcp-field-label', labelText), control);
      return wrap;
    };
    const mcpNameIn = document.createElement('input');
    mcpNameIn.type = 'text';
    mcpNameIn.className = 'mcp-input';
    mcpNameIn.placeholder = 'e.g. suno or github';
    mcpNameIn.autocomplete = 'off';
    const mcpScopeSel = document.createElement('select');
    mcpScopeSel.className = 'sb-select mcp-select';
    const optGlobal = document.createElement('option'); optGlobal.value = 'global'; optGlobal.textContent = 'Global (~/.gemini/config)';
    const optWs = document.createElement('option'); optWs.value = 'workspace'; optWs.textContent = 'Workspace (.agents)';
    mcpScopeSel.append(optGlobal, optWs);
    const mcpTypeSel = document.createElement('select');
    mcpTypeSel.className = 'sb-select mcp-select';
    const optHttp = document.createElement('option'); optHttp.value = 'http'; optHttp.textContent = 'HTTP (Streamable HTTP)';
    const optStdio = document.createElement('option'); optStdio.value = 'stdio'; optStdio.textContent = 'Stdio (Local command)';
    mcpTypeSel.append(optHttp, optStdio);
    const mcpUrlIn = document.createElement('input');
    mcpUrlIn.type = 'url';
    mcpUrlIn.className = 'mcp-input';
    mcpUrlIn.placeholder = 'https://example.com/mcp';
    mcpUrlIn.autocomplete = 'off';
    const mcpCmdIn = document.createElement('input');
    mcpCmdIn.type = 'text';
    mcpCmdIn.className = 'mcp-input';
    mcpCmdIn.placeholder = 'npx';
    mcpCmdIn.autocomplete = 'off';
    const mcpArgsIn = document.createElement('input');
    mcpArgsIn.type = 'text';
    mcpArgsIn.className = 'mcp-input';
    mcpArgsIn.placeholder = '-y @modelcontextprotocol/server-filesystem .';
    mcpArgsIn.autocomplete = 'off';
    const mcpTimeoutIn = document.createElement('input');
    mcpTimeoutIn.type = 'number';
    mcpTimeoutIn.className = 'mcp-input';
    mcpTimeoutIn.placeholder = '300 (optional)';

    const fName = mkField('Name', mcpNameIn);
    const fScope = mkField('Scope', mcpScopeSel);
    const fType = mkField('Transport', mcpTypeSel);
    const fUrl = mkField('Server URL', mcpUrlIn, 'mcp-field-wide');
    const fCmd = mkField('Command', mcpCmdIn);
    const fArgs = mkField('Arguments', mcpArgsIn, 'mcp-field-wide');
    const fTimeout = mkField('Timeout (s)', mcpTimeoutIn);
    const syncMcpFormType = () => {
      const isHttp = mcpTypeSel.value === 'http';
      fUrl.hidden = !isHttp;
      fCmd.hidden = isHttp;
      fArgs.hidden = isHttp;
    };
    mcpTypeSel.addEventListener('change', syncMcpFormType);
    syncMcpFormType();
    mcpFormGrid.append(fName, fScope, fType, fUrl, fCmd, fArgs, fTimeout);

    const mcpFormErr = h('div', 'mcp-form-err');
    const mcpFormBtns = h('div', 'mcp-form-btns');
    const mcpSaveBtn = h('button', 'mcp-btn primary', 'Save server');
    mcpSaveBtn.type = 'submit';
    const mcpCancelBtn = h('button', 'mcp-btn', 'Cancel');
    mcpCancelBtn.type = 'button';
    mcpCancelBtn.addEventListener('click', () => { mcpAdding = false; mcpFormErr.textContent = ''; renderMcp(); });
    mcpFormBtns.append(mcpSaveBtn, mcpCancelBtn);
    mcpForm.append(mcpFormTitle, mcpFormGrid, mcpFormErr, mcpFormBtns);
    mcpForm.addEventListener('submit', ev => {
      ev.preventDefault();
      const name = mcpNameIn.value.trim();
      const scope = mcpScopeSel.value;
      const transport = mcpTypeSel.value;
      const payload = { action: 'add', name, scope, transport };
      if (transport === 'http') payload.url = mcpUrlIn.value.trim();
      else {
        payload.command = mcpCmdIn.value.trim();
        payload.args = parseShellArgs(mcpArgsIn.value.trim());
      }
      const tVal = Number(mcpTimeoutIn.value.trim());
      if (mcpTimeoutIn.value.trim() && Number.isFinite(tVal) && tVal !== 0) payload.timeoutSeconds = Math.trunc(tVal);
      mutateMcp(payload, () => {
        mcpAdding = false;
        mcpNameIn.value = '';
        mcpUrlIn.value = '';
        mcpCmdIn.value = '';
        mcpArgsIn.value = '';
        mcpTimeoutIn.value = '';
        mcpFormErr.textContent = '';
      }, err => { mcpFormErr.textContent = err; });
    });

    const mcpListEl = h('div', 'mcp-list');
    const mcpOrphansEl = h('div', 'mcp-orphans');
    mcpInner.append(mcpBanner, mcpErrorBar, mcpForm, mcpListEl, mcpOrphansEl);
    mcpBody.appendChild(mcpInner);
    mcpEl.append(mcpHead, mcpBody);
    el.appendChild(mcpEl);

    function openMcp() {
      if (!canMcp()) return;
      if (boardOpen) closeBoard(false);
      if (!mcpOpen) {
        mcpOpen = true;
        mcpEl.hidden = false;
        el.classList.add('board-open');
      }
      mcpConfirmRemove = '';
      renderMcp();
      if (!opts.touch) mcpEl.focus({ preventScroll: true });
      loadMcp(true);
    }

    function closeMcp(restoreFocus) {
      if (!mcpOpen) return;
      mcpOpen = false;
      mcpEl.hidden = true;
      mcpAdding = false;
      mcpConfirmRemove = '';
      if (!boardOpen) el.classList.remove('board-open');
      if (mcpAbort) { try { mcpAbort.abort(); } catch { } mcpAbort = null; }
      if (restoreFocus && !opts.touch && !input.disabled) input.focus({ preventScroll: true });
    }

    function onMcpVisibility() {
      if (!document.hidden && mcpOpen && !away()) loadMcp(true);
    }
    document.addEventListener('visibilitychange', onMcpVisibility);

    async function loadMcp(probe = true) {
      if (disposed) return null;
      if (isLiveMcp()) {
        mcpLoading = true;
        mcpError = '';
        renderMcp();
        try {
          const data = await sendLiveMcp({ action: 'status' });
          mcpSnap = data;
          return data;
        } catch (err) {
          mcpError = err && err.message ? err.message : 'Could not read MCP servers.';
          return null;
        } finally {
          mcpLoading = false;
          renderMcp();
        }
      }
      if (!opts.mcpUrl) return null;
      if (mcpAbort) { try { mcpAbort.abort(); } catch { } }
      const ac = new AbortController();
      mcpAbort = ac;
      mcpLoading = true;
      mcpError = '';
      renderMcp();
      try {
        const res = await fetch(opts.mcpUrl(probe), { cache: 'no-store', signal: ac.signal });
        if (ac.signal.aborted) return null;
        const data = await res.json().catch(() => ({}));
        if (!res.ok) {
          mcpError = data.error || `Could not read MCP servers (HTTP ${res.status}).`;
          return null;
        }
        mcpSnap = data;
        if (mcpAuthLaunched) {
          const hit = (data.servers || []).find(s => s.name === mcpAuthLaunched);
          if (hit && !hit.needsAuth && hit.hasOAuthToken) mcpDirty = true;
        }
        return data;
      } catch (err) {
        if (!ac.signal.aborted) mcpError = `Could not reach MCP service: ${err && err.message || 'network error'}`;
        return null;
      } finally {
        if (mcpAbort === ac) { mcpAbort = null; mcpLoading = false; renderMcp(); }
      }
    }

    async function mutateMcp(payload, onOk, onErr) {
      if (mcpBusy) return false;
      if (isLiveMcp()) {
        mcpBusy = true;
        mcpError = '';
        renderMcp();
        try {
          const data = await sendLiveMcp(payload);
          mcpSnap = data;
          mcpConfirmRemove = '';
          if (onOk) onOk(data);
          return true;
        } catch (err) {
          const msg = err && err.message ? err.message : 'MCP update failed.';
          if (onErr) onErr(msg); else mcpError = msg;
          return false;
        } finally {
          mcpBusy = false;
          renderMcp();
        }
      }
      if (!opts.mcpUrl) return false;
      mcpBusy = true;
      mcpError = '';
      renderMcp();
      try {
        const res = await fetch(opts.mcpUrl(true), {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify(payload),
          cache: 'no-store',
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) {
          const msg = data.error || `MCP update failed (HTTP ${res.status}).`;
          if (onErr) onErr(msg); else mcpError = msg;
          return false;
        }
        mcpSnap = data;
        mcpDirty = true;
        mcpConfirmRemove = '';
        if (onOk) onOk(data);
        return true;
      } catch (err) {
        const msg = `Could not update MCP config: ${err && err.message || 'network error'}`;
        if (onErr) onErr(msg); else mcpError = msg;
        return false;
      } finally {
        mcpBusy = false;
        renderMcp();
      }
    }

    function triggerMcpReconnect() {
      if (isLiveMcp()) {
        mutateMcp({ action: 'reload' });
        return;
      }
      if (!opts.canReconnectHost) return;
      if (model.state === 'busy' || model.state === 'waiting') {
        mcpError = 'Finish or stop the current turn before reconnecting this session.';
        renderMcp();
        return;
      }
      mcpDirty = false;
      mcpAuthLaunched = '';
      mcpError = '';
      renderMcp();
      post({ type: 'restartHost', id });
      closeMcp(false);
    }

    async function runMcpCommand(req) {
      if (req.action === 'open') { openMcp(); return; }
      if (req.action === 'list') {
        const data = await loadMcp(true);
        if (!data) {
          model.add({ kind: 'note', tone: 'error', text: mcpError || 'Could not list Antigravity MCP servers.' });
        } else {
          const needs = (data.servers || []).filter(s => s.needsAuth).map(s => s.name);
          const suffix = needs.length ? ` Needs OAuth sign-in: ${needs.join(', ')}.` : '';
          model.add({ kind: 'note', tone: 'plain', text: mcpSummaryNote(data) + suffix });
        }
        schedule();
        return;
      }
      const ok = await mutateMcp(req, () => {
        const verb = req.action === 'add' ? `Saved MCP server "${req.name}"`
          : req.action === 'remove' ? `Removed MCP server "${req.name}"`
          : req.disabled ? `Disabled MCP server "${req.name}"` : `Enabled MCP server "${req.name}"`;
        const hint = opts.canReconnectHost ? 'Run /mcp and click Reconnect (or restart the tab) to apply.' : 'Restart this session on desktop to apply.';
        model.add({ kind: 'note', tone: 'plain', text: `${verb}. ${hint}` });
        schedule();
      }, err => {
        model.add({ kind: 'note', tone: 'error', text: err });
        schedule();
      });
      if (!ok && mcpError) {
        model.add({ kind: 'note', tone: 'error', text: mcpError });
        schedule();
      }
    }

    function syncMcpTurnState() {
      const live = isLiveMcp();
      const busyTurn = model.state === 'busy' || model.state === 'waiting';
      mcpAddBtn.hidden = live;
      if (live) {
        mcpReconnectBtn.hidden = !(mcpSnap && mcpSnap.canReconnect && !mcpSnap.canToggle);
        mcpReconnectBtn.textContent = 'Reload MCP';
        mcpReconnectBtn.disabled = mcpBusy;
        mcpReconnectBtn.classList.remove('primary');
        mcpReconnectBtn.title = `Reload MCP servers in this ${model.catalog.agent} session`;
      } else {
        mcpReconnectBtn.hidden = !opts.canReconnectHost;
        mcpReconnectBtn.textContent = 'Reconnect';
        mcpReconnectBtn.disabled = mcpBusy || busyTurn;
        mcpReconnectBtn.classList.toggle('primary', mcpDirty && !busyTurn);
        mcpReconnectBtn.title = busyTurn
          ? 'Finish or stop the current turn before reconnecting'
          : 'Restart this Antigravity session to reload MCP configs and OAuth tokens';
      }
      const bannerBtn = mcpBanner.querySelector('button.mcp-btn');
      if (bannerBtn) bannerBtn.disabled = mcpBusy || busyTurn;
    }

    function renderMcp() {
      if (!mcpOpen) return;
      const servers = (mcpSnap && Array.isArray(mcpSnap.servers)) ? mcpSnap.servers : [];
      const enabledCount = servers.filter(s => !s.disabled && !s.shadowed).length;
      const needsAuthCount = servers.filter(s => s.needsAuth).length;

      mcpStatePill.dataset.mode = mcpLoading || mcpBusy ? 'watching' : mcpError ? 'offline' : 'live';
      mcpStateText.textContent = mcpBusy ? 'Saving…'
        : mcpLoading ? 'Checking…'
        : mcpSnap ? `${enabledCount} enabled` + (needsAuthCount ? ` · ${needsAuthCount} needs auth` : '')
        : 'Ready';

      mcpRefreshBtn.disabled = mcpLoading || mcpBusy;
      mcpAddBtn.textContent = mcpAdding ? 'Cancel add' : '+ Add';
      mcpAddBtn.disabled = mcpBusy;
      const busyTurn = model.state === 'busy' || model.state === 'waiting';
      syncMcpTurnState();

      mcpMeta.textContent = '';
      if (mcpSnap) {
        const addLink = (label, filePath, exists) => {
          if (!filePath) return;
          if (!opts.touch) {
            const btn = h('button', 'mcp-link', label);
            btn.type = 'button';
            btn.title = filePath;
            btn.addEventListener('click', () => post({ type: 'open', uri: filePath }));
            mcpMeta.appendChild(btn);
          } else {
            mcpMeta.appendChild(h('span', 'mcp-path', `${label}: ${filePath}${exists ? '' : ' (not created yet)'}`));
          }
        };
        addLink('Global config', mcpSnap.globalConfigPath, mcpSnap.hasGlobalConfig);
        if (mcpSnap.workspaceConfigPath) addLink(mcpSnap.hasWorkspaceConfig ? 'Workspace config' : 'Workspace (.agents)', mcpSnap.workspaceConfigPath, mcpSnap.hasWorkspaceConfig);
        optWs.disabled = !mcpSnap.workspaceConfigPath;
        if (optWs.disabled && mcpScopeSel.value === 'workspace') mcpScopeSel.value = 'global';
      }

      mcpBanner.textContent = '';
      if (mcpAuthLaunched || mcpDirty) {
        mcpBanner.hidden = false;
        const msg = mcpAuthLaunched
          ? `Opened AGY CLI /mcp${mcpAuthLaunched !== '*' ? ` for ${mcpAuthLaunched}` : ''} in a new tab. After completing sign-in, click Refresh and Reconnect to load the token here.`
          : opts.canReconnectHost
            ? 'MCP configuration changed. Reconnect this session so Antigravity picks up the updated servers.'
            : 'MCP configuration changed. Restart this session from the desktop app to reload MCP servers.';
        mcpBanner.appendChild(h('span', 'mcp-banner-text', msg));
        if (opts.canReconnectHost) {
          const rec = h('button', 'mcp-btn primary', 'Reconnect now');
          rec.type = 'button';
          rec.disabled = mcpBusy || busyTurn;
          rec.addEventListener('click', () => triggerMcpReconnect());
          mcpBanner.appendChild(rec);
        }
      } else {
        mcpBanner.hidden = true;
      }

      mcpErrorBar.textContent = '';
      if (mcpError) {
        mcpErrorBar.hidden = false;
        mcpErrorBar.appendChild(h('span', 'mcp-error-text', mcpError));
        const dis = h('button', 'mcp-btn', 'Dismiss');
        dis.type = 'button';
        dis.addEventListener('click', () => { mcpError = ''; renderMcp(); });
        mcpErrorBar.appendChild(dis);
      } else {
        mcpErrorBar.hidden = true;
      }

      mcpForm.hidden = !mcpAdding;
      mcpSaveBtn.disabled = mcpBusy;

      mcpListEl.textContent = '';
      const agentLabel = model.catalog.agent || 'Agent';
      if (!mcpSnap && mcpLoading) {
        mcpListEl.appendChild(h('div', 'sb-empty', `Loading ${agentLabel} MCP servers…`));
      } else if (!servers.length) {
        const empty = h('div', 'sb-empty');
        empty.append(
          h('div', 'sb-empty-title', 'No MCP servers configured'),
          h('div', 'sb-empty-body', isLiveMcp()
            ? `No active MCP servers reported by this ${agentLabel} session.`
            : 'Add a Streamable HTTP or local stdio MCP server to expose external tools to Antigravity.'),
        );
        if (!isLiveMcp()) {
          const addNow = h('button', 'mcp-btn primary', '+ Add MCP server');
          addNow.type = 'button';
          addNow.addEventListener('click', () => { mcpAdding = true; renderMcp(); mcpNameIn.focus({ preventScroll: true }); });
          empty.appendChild(addNow);
        }
        mcpListEl.appendChild(empty);
      } else {
        for (const srv of servers) {
          const info = mcpStatusInfo(srv);
          const cardKey = `${srv.scope}:${srv.name}`;
          const card = h('article', 'mcp-card');
          card.dataset.tone = info.tone;

          const top = h('div', 'mcp-card-top');
          const ident = h('div', 'mcp-ident');
          ident.append(
            h('span', 'mcp-dot'),
            h('span', 'mcp-name', srv.name),
            h('span', 'sb-pill', srv.scope === 'plugin' && srv.plugin ? `Plugin: ${srv.plugin}` : srv.scope),
            h('span', 'sb-pill', srv.transport.toUpperCase()),
            h('span', 'mcp-status-badge', info.label),
          );

          const actions = h('div', 'mcp-actions');
          const canOAuth = srv.transport === 'http' && !srv.disabled && !srv.shadowed && !srv.hasHeaders && !srv.authProviderType;
          if (canOAuth && opts.canMcpAuthCli) {
            const authBtn = h('button', 'mcp-btn' + (srv.needsAuth ? ' primary' : ''), srv.hasOAuthToken ? 'Re-authenticate…' : 'Authenticate in AGY CLI…');
            authBtn.type = 'button';
            authBtn.title = 'Open an AGY CLI terminal at /mcp to run OAuth sign-in';
            authBtn.addEventListener('click', () => {
              mcpAuthLaunched = srv.name || '*';
              post({ type: 'mcpAuth', id, server: srv.name });
              renderMcp();
            });
            actions.appendChild(authBtn);
          }
          if (srv.canToggle && !srv.editable) {
            const tog = h('button', 'mcp-btn', srv.disabled ? 'Enable' : 'Disable');
            tog.type = 'button';
            tog.disabled = mcpBusy;
            tog.addEventListener('click', () => mutateMcp({ action: 'toggle', name: srv.name, enabled: !!srv.disabled }));
            actions.appendChild(tog);
          }
          if (srv.canReconnect && !srv.editable) {
            const rec = h('button', 'mcp-btn', 'Reconnect');
            rec.type = 'button';
            rec.disabled = mcpBusy;
            rec.addEventListener('click', () => mutateMcp({ action: 'reconnect', name: srv.name }));
            actions.appendChild(rec);
          }
          if (srv.editable) {
            const tog = h('button', 'mcp-btn', srv.disabled ? 'Enable' : 'Disable');
            tog.type = 'button';
            tog.disabled = mcpBusy;
            tog.addEventListener('click', () => mutateMcp({ action: 'toggle', name: srv.name, scope: srv.scope, disabled: !srv.disabled }));
            actions.appendChild(tog);

            const confirming = mcpConfirmRemove === cardKey;
            const rem = h('button', 'mcp-btn' + (confirming ? ' danger' : ''), confirming ? 'Confirm remove' : 'Remove');
            rem.type = 'button';
            rem.disabled = mcpBusy;
            rem.addEventListener('click', () => {
              if (!confirming) { mcpConfirmRemove = cardKey; renderMcp(); return; }
              mutateMcp({ action: 'remove', name: srv.name, scope: srv.scope });
            });
            actions.appendChild(rem);
          }
          top.append(ident, actions);
          card.appendChild(top);

          if (srv.target) card.appendChild(h('div', 'mcp-target', srv.target));

          const detailParts = [];
          if (srv.statusDetail) detailParts.push(srv.statusDetail);
          if (srv.timeoutSeconds) detailParts.push(`timeout ${srv.timeoutSeconds}s`);
          if (srv.headerKeys && srv.headerKeys.length) detailParts.push(`headers: ${srv.headerKeys.join(', ')}`);
          if (srv.envKeys && srv.envKeys.length) detailParts.push(`env: ${srv.envKeys.join(', ')}`);
          if (srv.hasManualOAuth) detailParts.push('custom OAuth client');
          if (detailParts.length) card.appendChild(h('div', 'mcp-detail', detailParts.join(' · ')));

          if (srv.needsAuth && !opts.canMcpAuthCli) {
            card.appendChild(h('div', 'mcp-auth-hint', 'OAuth sign-in runs in AGY CLI (/mcp) on desktop.'));
          }

          const tools = Array.isArray(srv.tools) ? srv.tools : [];
          if (tools.length) {
            const det = h('details', 'mcp-tools');
            if (openedMcpTools.has(cardKey)) det.open = true;
            det.addEventListener('toggle', () => { if (det.open) openedMcpTools.add(cardKey); else openedMcpTools.delete(cardKey); });
            const activeTools = tools.filter(t => !t.disabled).length;
            const eagerTools = tools.filter(t => t.eager && !t.disabled).length;
            const sum = h('summary', 'mcp-tools-sum');
            sum.appendChild(h('span', 'mcp-tools-label', `Tools (${activeTools}/${tools.length} cached${eagerTools ? `, ${eagerTools} eager` : ''})`));
            const cachedMs = srv.toolsCachedAt ? Date.parse(srv.toolsCachedAt) : NaN;
            if (Number.isFinite(cachedMs)) sum.appendChild(h('span', 'mcp-tools-time', 'cached ' + ago(cachedMs, Date.now())));
            const tBody = h('div', 'mcp-tools-body');

            const listWrap = h('div', 'mcp-tool-list');
            const renderToolRows = query => {
              const q = String(query || '').trim().toLowerCase();
              const filtered = q ? tools.filter(t => (t.name + ' ' + (t.summary || '')).toLowerCase().includes(q)) : tools;
              listWrap.textContent = '';
              if (!filtered.length) { listWrap.appendChild(h('div', 'sb-note', 'No tools match that filter.')); return; }
              for (const t of filtered) {
                const row = h('div', 'mcp-tool-row' + (t.disabled ? ' disabled' : ''));
                const infoBox = h('div', 'mcp-tool-info');
                infoBox.appendChild(h('span', 'mcp-tool-name', t.name));
                if (t.summary) infoBox.appendChild(h('span', 'mcp-tool-desc', t.summary));
                row.appendChild(infoBox);
                if (srv.canToggle && !srv.editable) {
            const tog = h('button', 'mcp-btn', srv.disabled ? 'Enable' : 'Disable');
            tog.type = 'button';
            tog.disabled = mcpBusy;
            tog.addEventListener('click', () => mutateMcp({ action: 'toggle', name: srv.name, enabled: !!srv.disabled }));
            actions.appendChild(tog);
          }
          if (srv.canReconnect && !srv.editable) {
            const rec = h('button', 'mcp-btn', 'Reconnect');
            rec.type = 'button';
            rec.disabled = mcpBusy;
            rec.addEventListener('click', () => mutateMcp({ action: 'reconnect', name: srv.name }));
            actions.appendChild(rec);
          }
          if (srv.editable) {
                  const chips = h('div', 'mcp-tool-chips');
                  const eagerBtn = h('button', 'mcp-chip' + (t.eager ? ' on' : ''), t.eager ? 'Eager' : 'Lazy');
                  eagerBtn.type = 'button';
                  eagerBtn.disabled = mcpBusy || t.disabled;
                  eagerBtn.title = t.eager ? 'Preloaded in every turn (click for lazy)' : 'Loaded on demand (click for eager)';
                  eagerBtn.addEventListener('click', () => mutateMcp({ action: 'toggleEager', name: srv.name, scope: srv.scope, tool: t.name, eager: !t.eager }));
                  const enBtn = h('button', 'mcp-chip' + (t.disabled ? '' : ' on'), t.disabled ? 'Off' : 'On');
                  enBtn.type = 'button';
                  enBtn.disabled = mcpBusy;
                  enBtn.title = t.disabled ? 'Enable this tool' : 'Disable this tool';
                  enBtn.addEventListener('click', () => mutateMcp({ action: 'toggleTool', name: srv.name, scope: srv.scope, tool: t.name, enabled: t.disabled }));
                  chips.append(eagerBtn, enBtn);
                  row.appendChild(chips);
                }
                listWrap.appendChild(row);
              }
            };

            if (tools.length > 8) {
              const filterIn = document.createElement('input');
              filterIn.type = 'search';
              filterIn.className = 'sb-search mcp-tool-filter';
              filterIn.placeholder = `Filter ${tools.length} tools…`;
              filterIn.value = mcpToolFilters.get(cardKey) || '';
              filterIn.addEventListener('input', () => {
                mcpToolFilters.set(cardKey, filterIn.value);
                renderToolRows(filterIn.value);
              });
              tBody.appendChild(filterIn);
            }
            renderToolRows(mcpToolFilters.get(cardKey) || '');
            tBody.appendChild(listWrap);
            det.append(sum, tBody);
            card.appendChild(det);
          }

          mcpListEl.appendChild(card);
        }
      }

      const orphans = (mcpSnap && Array.isArray(mcpSnap.orphanedCaches)) ? mcpSnap.orphanedCaches : [];
      mcpOrphansEl.hidden = orphans.length === 0;
      mcpOrphansEl.textContent = orphans.length ? `Cached tool schemas from unconfigured servers: ${orphans.join(', ')}` : '';
    }

    // ---- the socket ----

    function connect() {
      if (closed) return;
      // The deck attaches to the host itself; a phone attaches through the gateway, which names its own address.
      const sock = new WebSocket(opts.socketUrl ? opts.socketUrl(seq) : `ws://127.0.0.1:${port}/attach?token=${encodeURIComponent(token)}&after=${seq}`);
      sock.binaryType = 'arraybuffer';
      ws = sock;
      let openedAt = 0;
      sock.onopen = () => { openedAt = Date.now(); connected = true; post({ type: 'connected', id }); schedule(); };
      sock.onmessage = ev => timed('chat-data', id, () => {
        if (typeof ev.data === 'string') {
          let msg;
          try { msg = JSON.parse(ev.data); } catch { return; }
          if (msg.type === 'snapshot') {
            // A host that can move between conversations says whether what follows begins mid-line; before that, a
            // scrollback that did not start at its first byte always might.
            if (startsOver(seq, epoch, msg)) { recall = new Recall(); recallSeeded = false; model.reset(); goalBusy = false; disarmGoalClear(); reader = new LineReader(msg.cut !== undefined ? !!msg.cut : msg.start > 0); paged = false; }
            if ((msg.epoch || 0) !== epoch) resuming = '';
            epoch = msg.epoch || 0;
            hostRevision = msg.chat || 0;
            model.attached(hostRevision);
            behind.hidden = hostRevision >= HOST_REPLAYS;
            seq = msg.start;
            // `start` says nothing about what came before: a viewer that reattaches asks for what follows the
            // last byte it has, and is answered from there. The host says whether its transcript goes back further.
            hostPages = msg.chat >= 3;
            if (!paged) model.earlier = !!msg.earlier;
            takeDraft(msg.session);
            if (msg.session) resetBoardForSession(msg.session);
            if (msg.title) post({ type: 'title', id, title: msg.title });
          } else if (msg.type === 'live') {
            if (msg.line && msg.line.type === 'control_response') goalBusy = false;
            model.live(msg.line);
          }
          else if (msg.type === 'history') { gotEarlier(msg); return; }
          else if (msg.type === 'sessions') { gotSessions(msg); return; }
          else if (msg.type === 'resumed') notResumed(msg);
          else if (msg.type === 'renamed') gotRenamed(msg);
          else if (msg.type === 'commands') gotCommands(msg);
          else if (msg.type === 'mcp') { gotMcp(msg); return; }
          else if (msg.type === 'forked') gotForked(msg);
          else if (msg.type === 'rewound') gotRewound(msg);
          else if (msg.type === 'bg_tasks') model.setBgTasks(msg);
          else if (msg.type === 'task_result') gotTaskResult(msg);
          else if (msg.type === 'cwd_changed') gotCwdChanged(msg);
          else if (msg.type === 'btw_answer') { gotBtwAnswer(msg); return; }
          else if (msg.type === 'catalog') {
            model.setCatalog(msg);
            picker.accept = model.catalog.audio
              ? 'image/png,image/jpeg,image/gif,image/webp,application/pdf,.pdf,audio/*,.mp3,.wav,.m4a,.ogg,.flac'
              : 'image/png,image/jpeg,image/gif,image/webp,application/pdf,.pdf';
            addImage.title = model.catalog.audio ? 'Attach image, PDF, or audio' : 'Attach image or PDF';
            addImage.setAttribute('aria-label', addImage.title);
            paintMenu();
          }
          else if (msg.type === 'settings') { hostTakesImages = true; model.setSettings(msg); }
          else if (msg.type === 'goal') { goalBusy = false; disarmGoalClear(); model.setGoal(msg); }
          else if (msg.type === 'usage') { model.setUsage(msg); }
          else if (msg.type === 'rate_limits') { model.setRateLimits(msg); }
          else if (msg.type === 'turn_diff') { model.setTurnDiff(msg); }
          else if (msg.type === 'queue') { model.setQueue(msg); }
          else if (msg.type === 'title') post({ type: 'title', id, title: msg.title });
          else if (msg.type === 'exit') { model.exited(msg.code); closed = true; if (boardOpen) renderBoard(); post({ type: 'exit', id, code: msg.code }); }
          schedule();
          return;
        }
        const bytes = new Uint8Array(ev.data);
        seq += bytes.length;
        for (const line of reader.push(bytes)) model.durable(line);
        schedule();
      });
      sock.onclose = () => {
        if (ws !== sock) return;
        ws = null;
        connected = false;
        goalBusy = false;
        disarmGoalClear();
        asked = '';
        resuming = '';
        endReload();
        closePicker();
        schedule();
        if (closed) return;
        if (openedAt && Date.now() - openedAt > 15000) retries = 0;
        const delay = Math.min(30000, 500 * Math.pow(2, Math.min(retries++, 6)));
        post({ type: 'disconnected', id, retryMs: delay });
        setTimeout(connect, delay);
      };
      sock.onerror = () => { };
    }

    if (opts.exited) { model.exited(''); closed = true; }
    // The deck names the conversation as it opens the pane; a host too old to name it in its snapshot is then
    // one whose restart still finds the draft.
    takeDraft(opts.session);
    paintStatus();
    if (!closed) connect();

    return {
      model,
      focus() { retime(false); if (mcpOpen) { mcpEl.focus({ preventScroll: true }); loadMcp(true); } else if (boardOpen) { boardEl.focus({ preventScroll: true }); pollBoardNow(); } else input.focus(); },
      openBoard,
      closeBoard: () => closeBoard(true),
      get boardOpen() { return boardOpen; },
      openMcp,
      closeMcp: () => closeMcp(true),
      get mcpOpen() { return mcpOpen; },
      // Type and send in one step, for a shell around the page that has its own way of taking words.
      send(text) { setBox(String(text || '')); grow(); return submit(); },
      get state() { return el.dataset.state; },
      paste(text) {
        if (!text) return;
        const at = input.selectionStart ?? input.value.length;
        input.setRangeText(text, at, input.selectionEnd ?? at, 'end');
        grow();
        paintStatus();
        keepDraft();
      },
      attachBase64,
      kill() { if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ type: 'kill' })); },
      applyLook(look) {
        el.style.setProperty('--chat-mono', `"${look.font}", "Cascadia Code", Consolas, monospace`);
        el.style.setProperty('--chat-size', Math.round(look.size * 96 / 72) + 'px');
        // The colours are the stylesheet's, in a dark and a light set; the shell says which, and how see-through its panes are.
        el.dataset.scheme = look.onDark ? 'dark' : 'light';
        el.style.setProperty('--chat-alpha', String(look.alpha ?? 1));
        el.style.colorScheme = look.onDark ? 'dark' : 'light';
        looks++;
        schedule();
      },
      dispose() {
        closed = true;
        disposed = true;
        stopBoardPoll();
        document.removeEventListener('visibilitychange', onBoardVisibility);
        document.removeEventListener('visibilitychange', onMcpVisibility);
        if (mcpAbort) { try { mcpAbort.abort(); } catch { } mcpAbort = null; }
        if (frame) cancelAnimationFrame(frame);
        if (later) clearTimeout(later);
        disarmGoalClear();
        if (shownAgain) shownAgain.disconnect();
        resized.disconnect();
        widePanes.delete(applyWide);
        clocks.delete(retime);
        endReload();
        try { if (ws) ws.close(); } catch { }
        for (const shot of shots) if (shot.url) URL.revokeObjectURL(shot.url);
        for (const item of model.items) for (const url of item.images || []) URL.revokeObjectURL(url);
      },
    };
  }

  root.ChatPane = Object.assign({ create }, api);
})(typeof window !== 'undefined' ? window : globalThis);
