"""Private screenshot storage. Only the metadata and cleanup queue live in SQL."""
import io
import logging
import os
import time
import uuid

import boto3
from botocore.config import Config
from botocore.exceptions import BotoCoreError, ClientError
from fastapi import HTTPException
from PIL import Image

from server import db

MAX_FILES = 6
MAX_BYTES = 5 * 1024 * 1024
FORMATS = {'PNG': 'image/png', 'JPEG': 'image/jpeg', 'WEBP': 'image/webp'}
STORAGE_ERRORS = (OSError, BotoCoreError, ClientError, ValueError)


def inspect_image(file):
    data = file.read(MAX_BYTES + 1)
    if len(data) > MAX_BYTES:
        raise HTTPException(413, '单张截图最多 5 MiB')
    try:
        with Image.open(io.BytesIO(data), formats=list(FORMATS)) as image:
            if image.width * image.height > 32_000_000 or getattr(image, 'n_frames', 1) != 1:
                raise ValueError('too large or animated')
            mime = FORMATS[image.format]
            image.verify()
        with Image.open(io.BytesIO(data)) as image:
            image.load()  # verify() alone does not decode JPEG pixel data.
    except (ValueError, OSError, SyntaxError, EOFError, Image.DecompressionBombError) as exc:
        raise HTTPException(422, '请上传有效的 PNG、JPEG 或 WebP 静态截图（最多 3200 万像素）') from exc
    return mime, data


def s3():
    return boto3.client('s3', endpoint_url=os.getenv('OPINION_S3_ENDPOINT') or None,
                        region_name=os.getenv('OPINION_S3_REGION') or 'us-east-1',
                        config=Config(signature_version='s3v4', connect_timeout=4, read_timeout=20,
                                      retries={'total_max_attempts': 2}, s3={'addressing_style': 'path'}))


def stage(mime, data):
    backend = os.getenv('OPINION_STORAGE', 'local').strip().lower()
    ident = uuid.uuid4().hex
    bucket, key = '', ident
    if backend == 's3':
        bucket = os.getenv('OPINION_S3_BUCKET', '').strip()
        prefix = os.getenv('OPINION_S3_PREFIX', 'opinion-attachments').strip('/')
        key = f'{prefix}/{ident}' if prefix else ident
        if not bucket or len(bucket) > 255 or len(key) > 512:
            raise HTTPException(503, '请检查截图存储的 bucket 和前缀配置')
    elif backend != 'local':
        raise HTTPException(503, '未知的截图存储后端')
    # Persist a cleanup ticket BEFORE touching storage. A crash or failed save
    # leaves an unlinked, unreadable object which the periodic worker can remove.
    with db.write() as conn:
        conn.execute('INSERT INTO opinion_attachments '
                     '(id,position,backend,bucket,object_key,mime,size,cleanup_after) VALUES(?,0,?,?,?,?,?,?)',
                     (ident, backend, bucket, key, mime, len(data), int(time.time()) + 3600))
    try:
        if backend == 'local':
            directory = db.DATA / 'opinion-attachments'
            directory.mkdir(mode=0o700, exist_ok=True)
            with (directory / ident).open('xb') as stream:
                stream.write(data)
        else:
            s3().put_object(Bucket=bucket, Key=key, Body=data, ContentType=mime)
    except STORAGE_ERRORS as exc:
        raise HTTPException(503, '截图存储暂不可用，记录未保存，请稍后重试') from exc
    return ident


def read(row):
    try:
        if row['backend'] == 'local':
            return (db.DATA / 'opinion-attachments' / row['id']).read_bytes()
        body = s3().get_object(Bucket=row['bucket'], Key=row['object_key'])['Body']
        try:
            return body.read(MAX_BYTES + 1)
        finally:
            body.close()
    except STORAGE_ERRORS as exc:
        raise HTTPException(503, '截图暂不可读取，请稍后重试') from exc


def cleanup():
    with db.read() as conn:
        rows = conn.execute('SELECT * FROM opinion_attachments WHERE record_id IS NULL '
                            'AND cleanup_after<=? ORDER BY cleanup_after LIMIT 50', (int(time.time()),)).fetchall()
    for row in rows:
        # Claim in SQL before I/O: an expired upload can no longer be attached.
        with db.write() as conn:
            if not conn.execute('UPDATE opinion_attachments SET cleanup_after=-1 WHERE id=? AND record_id IS NULL',
                                (row['id'],)).rowcount and row['cleanup_after'] != -1:
                continue
        try:
            if row['backend'] == 'local':
                (db.DATA / 'opinion-attachments' / row['id']).unlink(missing_ok=True)
            else:
                s3().delete_object(Bucket=row['bucket'], Key=row['object_key'])
        except STORAGE_ERRORS as exc:
            logging.warning('舆情截图 %s 清理失败：%s', row['id'], type(exc).__name__)
            with db.write() as conn:
                conn.execute('UPDATE opinion_attachments SET cleanup_after=? WHERE id=? AND record_id IS NULL',
                             (int(time.time()) + 300, row['id']))
            continue
        with db.write() as conn:
            conn.execute('DELETE FROM opinion_attachments WHERE id=? AND record_id IS NULL', (row['id'],))
