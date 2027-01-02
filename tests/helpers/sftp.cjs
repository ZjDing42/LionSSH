'use strict';
// A jailed, opt-in SFTP fixture. It only touches an explicit test-output directory.
const fs = require('node:fs');
const path = require('node:path');
const { utils: { sftp: { STATUS_CODE: S, OPEN_MODE: M } } } = require('ssh2');
function serveSftp(sftp, root, options, stats) {
  const handles = new Map(); let sequence = options.sftpHandleStart ?? 0, closed = false;
  stats.sftp ||= { reads: [], writes: [], opens: 0, requests: [], closedHandles: [] };
  const originalSend = sftp._protocol.channelData.bind(sftp._protocol);
  const protocol = Object.create(sftp._protocol);
  protocol.channelData = (id, buffer) => {
    if (id === sftp.outgoing.id && buffer.length === 9 && buffer[4] === 2) {
      const string = value => { const b = Buffer.from(value); const header = Buffer.alloc(4); header.writeUInt32BE(b.length); return Buffer.concat([header, b]); };
      buffer = Buffer.concat([buffer, string('posix-rename@openssh.com'), string('1')]); buffer.writeUInt32BE(buffer.length - 4);
    }
    return originalSend(id, buffer);
  };
  sftp._protocol = protocol;
  const local = remote => {
    const normalized = path.posix.resolve('/home/tester', remote);
    const full = path.resolve(root, `.${normalized}`);
    if (!full.startsWith(path.resolve(root) + path.sep) && full !== path.resolve(root)) throw Error('Outside fixture');
    return full;
  };
  const attrs = m => ({ mode: m.mode, size: m.size, uid: 1000, gid: 1000, atime: Math.floor(m.atimeMs / 1000), mtime: Math.floor(m.mtimeMs / 1000) });
  const status = (id, error) => { if (!closed) sftp.status(id, error ? error.code === 'ENOENT' ? S.NO_SUCH_FILE : error.code === 'EACCES' ? S.PERMISSION_DENIED : S.FAILURE : S.OK, error?.message || ''); };
  const on = (event, fn) => sftp.on(event, (id, ...args) => { stats.sftp.requests.push(event); try { fn(id, ...args); } catch (error) { status(id, error); } });
  const handle = object => { const key = Buffer.alloc(4); key.writeUInt32BE(++sequence); handles.set(sequence, object); return key; };
  const get = key => { const value = key.length === 4 && handles.get(key.readUInt32BE()); if (!value) throw Error('Invalid handle'); return value; };
  on('REALPATH', (id, name) => { const full = fs.realpathSync(local(name)); const remote = '/' + path.relative(root, full).split(path.sep).join('/'); sftp.name(id, [{ filename: remote, longname: remote, attrs: attrs(fs.statSync(full)) }]); });
  on('STAT', (id, name) => sftp.attrs(id, attrs(fs.statSync(local(name)))));
  on('LSTAT', (id, name) => {
    const reply = () => {
      if (closed) return;
      try { sftp.attrs(id, attrs(fs.lstatSync(local(name)))); }
      catch (error) { status(id, error); }
    };
    if (options.sftpLstat) options.sftpLstat(name, reply); else reply();
  });
  on('OPENDIR', (id, name) => sftp.handle(id, handle({ directory: local(name), done: false })));
  on('READDIR', (id, key) => { const h = get(key); if (h.done) return sftp.status(id, S.EOF); h.done = true;
    sftp.name(id, fs.readdirSync(h.directory).map(name => ({ filename: name, longname: name, attrs: attrs(fs.lstatSync(path.join(h.directory, name))) }))); });
  on('OPEN', (id, name, flags, attributes) => {
    const c = fs.constants; let mode = flags & M.WRITE ? flags & M.READ ? c.O_RDWR : c.O_WRONLY : c.O_RDONLY;
    if (flags & M.CREAT) mode |= c.O_CREAT; if (flags & M.TRUNC) mode |= c.O_TRUNC; if (flags & M.EXCL) mode |= c.O_EXCL;
    const fd = fs.openSync(local(name), mode, attributes.mode || 0o644); stats.sftp.opens++;
    sftp.handle(id, handle({ fd, name, pendingWrites: 0, closing: false, afterWrites: [] }));
  });
  on('READ', (id, key, offset, length) => {
    const h = get(key); const run = () => { if (closed || h.closing || h.fd === undefined) return; try {
      const cap = options.sftpMaxReadLen || 32768;
      const bytes = Buffer.alloc(Math.min(length, cap)); const count = fs.readSync(h.fd, bytes, 0, bytes.length, offset);
      stats.sftp.reads.push({ name: h.name, offset, count }); if (count) sftp.data(id, bytes.subarray(0, count)); else sftp.status(id, S.EOF);
    } catch (error) { status(id, error); } };
    if (options.sftpReadDelay) setTimeout(run, options.sftpReadDelay); else run();
  });
  on('WRITE', (id, key, offset, data) => {
    const h = get(key);
    if (h.closing || h.fd === undefined) return status(id, Error('Handle closing'));
    const bytes = Buffer.from(data);
    h.pendingWrites += 1;
    const run = () => {
      try {
        if (closed || h.fd === undefined) return;
        if (options.sftpFailWrite) return status(id, Object.assign(Error('Simulated write failure'), { code: 'EACCES' }));
        if (options.failWriteOnceAtOffset != null && offset <= options.failWriteOnceAtOffset && options.failWriteOnceAtOffset < offset + bytes.length) {
          options.failWriteOnceAtOffset = null;
          return status(id, Object.assign(Error('Simulated mid-stream write failure'), { code: 'EACCES' }));
        }
        fs.writeSync(h.fd, bytes, 0, bytes.length, offset);
        stats.sftp.writes.push({ name: h.name, offset, count: bytes.length });
        status(id);
      } catch (error) {
        status(id, error);
      } finally {
        h.pendingWrites -= 1;
        if (h.pendingWrites === 0 && h.afterWrites.length) {
          const ops = h.afterWrites.splice(0);
          for (const finish of ops) finish();
        }
      }
    };
    if (options.sftpWriteDelay) setTimeout(run, options.sftpWriteDelay); else run();
  });
  on('FSTAT', (id, key) => sftp.attrs(id, attrs(fs.fstatSync(get(key).fd))));
  on('FSETSTAT', (id, key, a) => {
    const h = get(key);
    if (h.closing || h.fd === undefined) return status(id, Error('Handle closing'));
    const run = () => {
      if (closed || h.fd === undefined) return status(id, Error('Invalid handle'));
      try {
        if (a.size !== undefined) fs.ftruncateSync(h.fd, a.size);
        status(id);
      } catch (error) {
        status(id, error);
      }
    };
    if (h.pendingWrites > 0) h.afterWrites.push(run); else run();
  });
  on('SETSTAT', (id, name, a) => { if (a.mode !== undefined) fs.chmodSync(local(name), a.mode); status(id); });
  on('CLOSE', (id, key) => {
    const h = get(key);
    const finish = () => {
      if (h.fd !== undefined) { fs.closeSync(h.fd); h.fd = undefined; }
      handles.delete(key.readUInt32BE());
      stats.sftp.closedHandles.push(key.toString('hex'));
      status(id);
    };
    h.closing = true;
    if (h.pendingWrites > 0) h.afterWrites.push(finish); else finish();
  });
  on('MKDIR', (id, name) => { fs.mkdirSync(local(name)); status(id); });
  on('REMOVE', (id, name) => { fs.unlinkSync(local(name)); status(id); });
  on('RMDIR', (id, name) => { fs.rmdirSync(local(name)); status(id); });
  on('RENAME', (id, from, to) => {
    if (fs.existsSync(local(to))) throw Error('Destination exists');
    fs.renameSync(local(from), local(to));
    if (options.dropRenameReplyOnce) { options.dropRenameReplyOnce = false; return status(id, Error('Simulated lost rename reply')); }
    status(id);
  });
  on('READLINK', (id, name) => sftp.name(id, [{ filename: fs.readlinkSync(local(name)), longname: '', attrs: {} }]));
  on('EXTENDED', (id, name, data) => {
    if (name !== 'posix-rename@openssh.com') return sftp.status(id, S.OP_UNSUPPORTED);
    let cursor = 0; const next = () => { const length = data.readUInt32BE(cursor); cursor += 4; const value = data.toString('utf8', cursor, cursor + length); cursor += length; return value; };
    const from = next(), to = next(); fs.renameSync(local(from), local(to));
    if (options.dropRenameReplyOnce) { options.dropRenameReplyOnce = false; return status(id, Error('Simulated lost rename reply')); }
    status(id);
  });
  sftp.on('close', () => { closed = true; for (const h of handles.values()) if (h.fd !== undefined) { try { fs.closeSync(h.fd); } catch {} } handles.clear(); });
}
module.exports = { serveSftp };
