"""Shared shift-handover ledger. Both workspaces use the same records, but their own session."""
import time
import uuid
from datetime import datetime
from typing import Literal
from urllib.parse import urlsplit
from zoneinfo import ZoneInfo

from fastapi import APIRouter, Depends, HTTPException, Query, Request
from fastapi.responses import JSONResponse, Response
from starlette.concurrency import run_in_threadpool
from starlette.datastructures import UploadFile

from server import db, keycloak, opinion_images, permissions

router = APIRouter(prefix='/api/{role}/opinions')
PAGE = 25
BODY_LIMIT = opinion_images.MAX_BYTES * opinion_images.MAX_FILES + 128 * 1024


def actor(request: Request, role: Literal['member', 'admin']):
    from server.app import _require_member_permission, _require_permission
    require = _require_member_permission if role == 'member' else _require_permission
    name = require(request, 'opinions')
    if request.method != 'GET' and request.headers.get('X-Opinion-Request') != '1':
        raise HTTPException(403, '请从站内台账提交')
    return name


def response(value):
    return JSONResponse(value, headers={'Cache-Control': 'private, no-store'})


@router.get('')
def listing(name=Depends(actor), q: str = Query('', max_length=250), offset: int = Query(0, ge=0),
            url: str = Query('', max_length=2048), record: uuid.UUID | None = None):
    where, args = '', []
    if record:
        where, args = ' WHERE id=?', [record.hex]
    elif url:
        where, args = ' WHERE url=?', [url]
    elif q.strip():
        where, args = ' WHERE INSTR(title,?)>0 OR INSTR(description,?)>0', [q.strip()] * 2
    manage = permissions.has(name, 'opinion_manage')
    with db.read() as conn:
        owner = keycloak.account_key(conn, name)
        rows = conn.execute('SELECT * FROM opinion_records' + where + ' ORDER BY created_at DESC,id DESC '
                            'LIMIT ? OFFSET ?', (*args, PAGE + 1, offset)).fetchall()
        records = []
        images = {}
        ids = [row['id'] for row in rows[:PAGE]]
        if ids:
            slots = ','.join('?' for _ in ids)
            for attachment in conn.execute(f'SELECT id,record_id FROM opinion_attachments WHERE record_id IN ({slots}) '
                                           'ORDER BY record_id,position', ids):
                images.setdefault(attachment['record_id'], []).append(attachment['id'])
        for row in rows[:PAGE]:
            item = dict(row)
            item['editable'] = item.pop('owner_key') == owner or manage
            item['images'] = images.get(row['id'], [])
            records.append(item)
    return response({'records': records, 'more': len(rows) > PAGE, 'manage': manage})


@router.get('/images/{ident}')
def image(ident: str, name=Depends(actor)):
    with db.read() as conn:
        row = conn.execute('SELECT * FROM opinion_attachments WHERE id=? AND record_id IS NOT NULL',
                           (ident,)).fetchone()
    if not row:
        raise HTTPException(404, '截图不存在')
    return Response(opinion_images.read(row), media_type=row['mime'], headers={'Cache-Control': 'private, no-store'})


def field(form, key, limit, required=True):
    value = form.get(key, '')
    if not isinstance(value, str) or len(value) > limit or (required and not value.strip()):
        raise HTTPException(422, f'{key} 无效（最多 {limit} 字）')
    return value.strip()


def check_edit(conn, ident, revision, name):
    row = conn.execute('SELECT * FROM opinion_records WHERE id=?', (ident,)).fetchone()
    if not row:
        if revision == 0:
            return
        raise HTTPException(404, '记录已删除')
    if not permissions.has(name, 'opinion_manage') and row['owner_key'] != keycloak.account_key(conn, name):
        raise HTTPException(403, '只能修改本人登记的记录')
    if row['revision'] != revision:
        raise HTTPException(409, '记录已被保存或修改，请刷新列表后再编辑')


def audit(conn, role, name, action, ident):
    stamp = datetime.now(ZoneInfo('Asia/Shanghai')).isoformat(timespec='seconds')
    conn.execute('INSERT INTO operation_log(at,actor,role,action,detail) VALUES(?,?,?,?,?)',
                 (stamp, name, role, action, ident))
    return stamp


def save(form, ident, revision, role, name):
    title = field(form, 'title', 250)
    description = field(form, 'description', 8000)
    url = field(form, 'url', 2048, required=False)
    if url:
        try:
            parts = urlsplit(url)
            if parts.scheme not in ('http', 'https') or not parts.hostname or any(c.isspace() for c in url):
                raise ValueError()
        except ValueError as exc:
            raise HTTPException(422, '请填写完整的 HTTP(S) 原帖链接') from exc
    keep = form.getlist('keep')
    files = form.getlist('images')
    if (not all(isinstance(k, str) for k in keep) or len(set(keep)) != len(keep)
            or not all(isinstance(f, UploadFile) for f in files)
            or len(files) + len(keep) > opinion_images.MAX_FILES or not (files or keep or url)):
        raise HTTPException(422, '需要链接或截图，截图最多 6 张')
    with db.read() as conn:
        check_edit(conn, ident, revision, name)
    staged = []
    for file in files:
        mime, data = opinion_images.inspect_image(file.file)
        staged.append(opinion_images.stage(mime, data))
    with db.write() as conn:
        if not permissions.has(name, 'opinions'):
            raise HTTPException(403, '当前账号没有舆情登记权限')
        check_edit(conn, ident, revision, name)
        existing = {r['id'] for r in conn.execute('SELECT id FROM opinion_attachments WHERE record_id=?', (ident,))}
        if not set(keep) <= existing:
            raise HTTPException(422, '保留的截图不属于此记录')
        stamp = audit(conn, role, name, '编辑舆情记录' if revision else '新增舆情记录', ident)
        if revision:
            conn.execute('UPDATE opinion_records SET title=?,description=?,url=?,revision=revision+1 WHERE id=?',
                         (title, description, url, ident))
        else:
            owner = keycloak.account_key(conn, name, create=True)
            if not owner:
                raise HTTPException(403, '账号已失效')
            conn.execute('INSERT INTO opinion_records(id,created_at,author,owner_key,title,description,url,revision) '
                         'VALUES(?,?,?,?,?,?,?,1)', (ident, stamp, name, owner, title, description, url))
        for removed in existing - set(keep):
            conn.execute('UPDATE opinion_attachments SET record_id=NULL,cleanup_after=0 WHERE id=?', (removed,))
        for position, key in enumerate(keep + staged):
            if key in existing:
                conn.execute('UPDATE opinion_attachments SET position=? WHERE id=?', (position, key))
            elif not conn.execute('UPDATE opinion_attachments SET record_id=?,position=?,cleanup_after=0 '
                                  'WHERE id=? AND record_id IS NULL AND cleanup_after>?',
                                  (ident, position, key, int(time.time()))).rowcount:
                raise HTTPException(409, '截图已过期，请重新提交')
    return {'id': ident, 'revision': revision + 1}


@router.put('/{ident}')
async def submit(ident: uuid.UUID, role: str, request: Request, revision: int = Query(ge=0), name=Depends(actor)):
    # Limit the entire stream, including chunked requests, before multipart spooling.
    received = 0

    async def bounded_receive():
        nonlocal received
        message = await request.receive()
        received += len(message.get('body', b''))
        if received > BODY_LIMIT:
            from starlette.formparsers import MultiPartException
            raise MultiPartException('上传超出 6 张截图的总大小限制')
        return message

    bounded = Request(request.scope, bounded_receive)
    async with bounded.form(max_files=6, max_fields=12) as form:
        return response(await run_in_threadpool(save, form, ident.hex, revision, role, name))


@router.delete('/{ident}')
def remove(ident: uuid.UUID, role: str, revision: int = Query(ge=1), name=Depends(actor)):
    with db.write() as conn:
        if not permissions.has(name, 'opinion_manage'):
            raise HTTPException(403, '删除需要舆情管理权限')
        check_edit(conn, ident.hex, revision, name)
        conn.execute('UPDATE opinion_attachments SET record_id=NULL,cleanup_after=0 WHERE record_id=?', (ident.hex,))
        conn.execute('DELETE FROM opinion_records WHERE id=?', (ident.hex,))
        audit(conn, role, name, '删除舆情记录', ident.hex)
    return response({'deleted': True})
