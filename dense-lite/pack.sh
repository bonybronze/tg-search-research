#!/bin/bash
set -euo pipefail
export TMPDIR=$HOME/.buildtmp/tmp
umask 077
src=$1
out=$2
mkdir "$out"
model=$src/model/model_quantized.onnx
tok=$src/tokenizer/tokenizer.json
zstd -8qc "$model" > "$out/model.zst"
zstd -8qc "$tok" > "$out/tokenizer.zst"
python3 -IB - "$src/dense-pilot.db" "$model" "$tok" <<'PY' | zstd -8qc > "$out/docs.zst"
import sys,sqlite3,hashlib,struct,json
c=sqlite3.connect('file:'+sys.argv[1]+'?mode=ro',uri=True)
sig='e5:1:192:'+':'.join(hashlib.file_digest(open(f,'rb'),'sha256').hexdigest() for f in sys.argv[2:])
if c.execute('select signature from encoder_info').fetchone()!=(sig,): raise ValueError('encoder mismatch')
for meta,vec in c.execute('select meta,vec from dense order by key'):
 if len(vec)!=384*4: raise ValueError('bad dimension')
 doc=json.loads(meta); doc['body']=doc['body'][:500]; b=json.dumps(doc,ensure_ascii=False,separators=(',',':')).encode()
 sys.stdout.buffer.write(struct.pack('<I',len(b))+b+vec)
PY
