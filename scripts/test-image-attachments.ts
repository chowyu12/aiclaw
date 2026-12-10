import test from 'node:test';
import assert from 'node:assert/strict';
import {readImage,imageDataURL,MAX_IMAGE_EDGE,pastedImagePath} from '../apps/desktop/src/renderer/attachments.ts';

test('small PNG and JPEG keep original bytes; other or oversized images normalize once',async()=>{
 const oldBitmap=globalThis.createImageBitmap,oldDocument=globalThis.document;
 let width=20,height=10,closed=0;const formats:string[]=[];const orientations:unknown[]=[];
 (globalThis as any).createImageBitmap=async(_file:unknown,options:unknown)=>{orientations.push(options);return {width,height,close(){closed++}}};
 (globalThis as any).document={createElement:()=>({getContext:()=>({drawImage(){}}),toDataURL:(mime:string)=>{formats.push(mime);return `data:${mime};base64,YWJj`}})};
 try {
  for(const type of ['image/png','image/jpeg']){
   const file=new File([Uint8Array.from([1,2,3])],'fixture',{type});
   const result=await readImage(file);assert.equal(result.data,'AQID');assert.equal(result.preview,`data:${type};base64,AQID`);
  }
  assert.deepEqual(formats,[]);
  width=MAX_IMAGE_EDGE*2;height=MAX_IMAGE_EDGE;
  await readImage(new File(['x'],'alpha.png',{type:'image/png'}));assert.equal(formats.at(-1),'image/png');
  await readImage(new File(['x'],'photo.jpg',{type:'image/jpeg'}));assert.equal(formats.at(-1),'image/jpeg');
  width=20;height=10;await readImage(new File(['x'],'other.webp',{type:'image/webp'}));assert.equal(formats.at(-1),'image/jpeg');
  assert.equal(closed,5);assert.ok(orientations.every((option:any)=>option.imageOrientation==='from-image'));
  assert.match(imageDataURL('iVBORw0KGgo='),/^data:image\/png/);
  assert.match(imageDataURL('R0lGODlh'),/^data:image\/gif;/);
  assert.match(imageDataURL(Buffer.from('RIFF\x20\0\0\0WEBP').toString('base64')), /^data:image\/webp;/);
 } finally {globalThis.createImageBitmap=oldBitmap;(globalThis as any).document=oldDocument;}
});

test('only a single local raster path is eligible for clipboard attachment', () => {
  for (const path of ['~/图.jpg', './a.png', 'C:\\Images\\x.gif']) {
    assert.equal(pastedImagePath(path), path);
  }
  assert.equal(pastedImagePath('"/tmp/屏幕 截图.PNG"'), '/tmp/屏幕 截图.PNG');
  assert.equal(pastedImagePath('file:///tmp/a%20b.webp'), '/tmp/a b.webp');
  assert.equal(pastedImagePath('file:///tmp/.\t./a%2509.webp'), '/tmp/.\t./a%09.webp');
  assert.equal(pastedImagePath('file:///tmp/a%09b.webp'), '/tmp/a\tb.webp');
  for (const text of ['看看 /tmp/a.png', 'https://example.com/a.jpg', 'file://example.com/x.jpg',
    '//files/share/a.jpg', 'file:////files/share/a.jpg', '/tmp/a.svg', '/tmp/a.jpg\n/tmp/b.jpg', 'relative/a.jpg']) {
    assert.equal(pastedImagePath(text), null, text);
  }
});

test('an image-path paste cannot read through an alias into protected storage', { skip: process.platform === 'win32' }, async () => {
  const { mkdtempSync, mkdirSync, writeFileSync, symlinkSync, rmSync } = await import('node:fs');
  const { tmpdir } = await import('node:os');
  const { join } = await import('node:path');
  const { readMedia } = await import('../apps/desktop/src/main/media-files.ts');
  const root = mkdtempSync(join(tmpdir(), 'aiclaw-paste-'));
  try {
    const privateDir = join(root, 'private');
    mkdirSync(privateDir);
    const protectedFile = join(privateDir, 'private.png');
    writeFileSync(protectedFile, 'fixture');
    symlinkSync(protectedFile, join(root, 'alias.png'));
    assert.throws(() => readMedia('alias.png', { base: root, protectedPaths: [privateDir] }), /凭据|credential/i);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
