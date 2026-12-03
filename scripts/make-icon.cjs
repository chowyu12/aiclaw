// Package the shared Android-style mark into native desktop and extension formats.
// Artwork: tauri-apps/tauri@bd9e9fd, crates/tauri-cli/templates/mobile/ios/Assets.xcassets/AppIcon.appiconset/AppIcon-512@2x.png.
const { app, nativeImage } = require("electron");
const { execFileSync } = require("node:child_process");
const { tmpdir } = require("node:os");
const path = require("path");
const fs = require("fs");
const ASSETS = path.join(__dirname, "..", "apps", "desktop", "assets");
const OUT = path.join(ASSETS, "icon.png");

app.whenReady().then(() => {
  const source = path.join(ASSETS, "logo-source.png");
  const image = nativeImage.createFromPath(source);
  if (image.isEmpty() || image.getSize().width !== 1024 || image.getSize().height !== 1024) {
    throw new Error("Expected a 1024 × 1024 application icon");
  }
  fs.copyFileSync(source, OUT);
  buildMobileIcons(source, image);

  // 各尺寸切一份，两个容器格式共用。缩放交给 Electron，比自己插值稳。
  const png = (size) => image.resize({ width: size, height: size, quality: "best" }).toPNG();
  // 小尺寸那两段要的是原始像素（见 buildIcns 里 ic04/ic05 的说明）。
  const mac = insetImage(image, 1024, 824);
  fs.writeFileSync(path.join(ASSETS, "icon-mac.png"), mac.toPNG());
  const bitmap = (size) => {
    const scaled = mac.resize({ width: size, height: size, quality: "best" });
    return { size, data: scaled.toBitmap() };
  };

  const icns = path.join(ASSETS, "icon.icns");
  fs.writeFileSync(icns, buildIcns(size => mac.resize({ width: size, height: size, quality: "best" }).toPNG(), bitmap));
  const ico = path.join(ASSETS, "icon.ico");
  fs.writeFileSync(ico, buildIco(png));

  // 浏览器扩展的图标：扩展页、工具栏、配对页都用它。与应用图标同一张图缩的。
  const extension = path.join(__dirname, "..", "apps", "browser-extension");
  const extensionIcons = [16, 32, 48, 128].map((size) => {
    const file = path.join(extension, `icon${size}.png`);
    fs.writeFileSync(file, png(size));
    return file;
  });

  const { width, height } = image.getSize();
  console.log(`source ${width}x${height}`);
  for (const file of [OUT, icns, ico, ...extensionIcons]) {
    console.log(`wrote ${file} ${fs.statSync(file).size} bytes`);
  }
  app.exit(0);
});

function insetImage(image, size, tile) {
  const inset = (size - tile) / 2;
  const pixels = image.resize({ width: tile, height: tile, quality: "best" }).toBitmap();
  const padded = Buffer.alloc(size * size * 4);
  for (let y = 0; y < tile; y++) {
    pixels.copy(padded, ((y + inset) * size + inset) * 4, y * tile * 4, (y + 1) * tile * 4);
  }
  return nativeImage.createFromBitmap(padded, { width: size, height: size });
}

// Android masks a 108 dp adaptive layer. Keep the mark inside its central
// 72 dp viewport. Other platforms use the full tile and their own corner mask.
function buildMobileIcons(source, image) {
  const staging = fs.mkdtempSync(path.join(tmpdir(), "aiclaw-icons-"));
  try {
    const fg = insetImage(image, 432, 288);
    fs.writeFileSync(path.join(staging, "foreground.png"), fg.toPNG());
    const manifest = path.join(staging, "manifest.json");
    fs.writeFileSync(manifest, JSON.stringify({ default: source, android_fg: "foreground.png" }));
    // Generate outside src-tauri so existing native build directories cannot
    // redirect output away from the checked-in resources.
    const out = path.join(staging, "icons");
    execFileSync(process.execPath, [require.resolve("@tauri-apps/cli/tauri.js"), "icon", manifest, "-o", out], {
      env: { ...process.env, ELECTRON_RUN_AS_NODE: "1" }, stdio: "inherit",
    });
    fs.cpSync(out, path.join(__dirname, "../apps/mobile/src-tauri/icons"), { recursive: true });
  } finally {
    fs.rmSync(staging, { recursive: true, force: true });
  }
}

/**
 * 组一个 .icns。
 *
 * 格式很简单：`icns` 魔数 + 总长度，后面一串「OSType + 段长 + 数据」，
 * 段长**含那 8 字节头**。大尺寸那几段直接塞 PNG。
 *
 * **16 与 32 必须用 ic04 / ic05，而它们只收 ARGB。** 早先这里图省事用了
 * icp4/icp5（能塞 PNG），结果访达列表视图里显示的不是我们的图标——那个
 * 视图用的正是 16/32 这两档。对照苹果自己的 iconutil 产出才看出来：
 * 它写的是 ic04/ic05，压根没有 icp*。这类问题不会报错，只会「图标不对」，
 * 而大图（dock、访达图标视图）一直是好的，所以很容易以为是缓存。
 */
function buildIcns(png, bitmap) {
  const types = [
    ["ic07", 128], ["ic08", 256], ["ic09", 512], ["ic10", 1024],
    ["ic11", 32], ["ic12", 64], ["ic13", 256], ["ic14", 512],
  ];
  const chunks = [];
  // 小尺寸走 ARGB，顺序与苹果的产出一致（小的在前）。
  for (const [osType, size] of [["ic04", 16], ["ic05", 32]]) {
    const data = encodeArgb(bitmap(size));
    const header = Buffer.alloc(8);
    header.write(osType, 0, 4, "ascii");
    header.writeUInt32BE(data.length + 8, 4);
    chunks.push(header, data);
  }
  for (const [osType, size] of types) {
    const data = png(size);
    const header = Buffer.alloc(8);
    header.write(osType, 0, 4, "ascii");
    header.writeUInt32BE(data.length + 8, 4);
    chunks.push(header, data);
  }
  const body = Buffer.concat(chunks);
  const head = Buffer.alloc(8);
  head.write("icns", 0, 4, "ascii");
  head.writeUInt32BE(body.length + 8, 4);
  return Buffer.concat([head, body]);
}

/**
 * 把像素编成 icns 的 ARGB 段：`ARGB` 魔数 + 四个通道各自 PackBits 压缩。
 *
 * Electron 给的 toBitmap() 是 BGRA 顺序（macOS 上），这里要按 A、R、G、B
 * 四个平面分别压——不是逐像素交错。顺序搞错不会报错，只会得到一张
 * 颜色错乱的图标。
 */
function encodeArgb({ size, data }) {
  const count = size * size;
  const planes = [[], [], [], []]; // A, R, G, B
  for (let i = 0; i < count; i++) {
    const offset = i * 4;
    planes[1].push(data[offset + 2]); // R
    planes[2].push(data[offset + 1]); // G
    planes[3].push(data[offset]); // B
    planes[0].push(data[offset + 3]); // A
  }
  return Buffer.concat([
    Buffer.from("ARGB", "ascii"),
    ...planes.map((plane) => packBits(Buffer.from(plane))),
  ]);
}

/**
 * PackBits（苹果那一版）。
 *
 * 规则：0x00–0x7F 表示后面跟 n+1 个原样字节；0x80–0xFF 表示把下一个字节
 * 重复 (n - 125) 次。重复段最少 3 个字节才划算，短于 3 的并进原样段。
 */
function packBits(input) {
  const out = [];
  let index = 0;
  while (index < input.length) {
    let run = 1;
    while (
      index + run < input.length &&
      run < 130 &&
      input[index + run] === input[index]
    ) {
      run++;
    }
    if (run >= 3) {
      out.push(run + 125, input[index]);
      index += run;
      continue;
    }
    // 原样段：一直收到下一个「连着 3 个相同」为止。
    const start = index;
    index++;
    while (index < input.length && index - start < 128) {
      if (
        index + 2 < input.length &&
        input[index] === input[index + 1] &&
        input[index] === input[index + 2]
      ) {
        break;
      }
      index++;
    }
    const literal = input.subarray(start, index);
    out.push(literal.length - 1, ...literal);
  }
  return Buffer.from(out);
}

/**
 * 组一个 .ico。
 *
 * 目录项里宽高各只占一个字节，**256 要写成 0**——这是格式规定的编码，
 * 写别的值 Windows 会认为目录项坏了，然后整张图都不显示。Vista 之后每一项
 * 可以直接是 PNG，不必转 BMP。
 */
function buildIco(png) {
  const sizes = [16, 24, 32, 48, 64, 128, 256];
  const images = sizes.map((size) => png(size));

  const header = Buffer.alloc(6);
  header.writeUInt16LE(0, 0); // reserved
  header.writeUInt16LE(1, 2); // 1 = 图标
  header.writeUInt16LE(images.length, 4);

  const entries = Buffer.alloc(16 * images.length);
  let offset = header.length + entries.length;
  images.forEach((data, index) => {
    const at = index * 16;
    const side = sizes[index] >= 256 ? 0 : sizes[index];
    entries.writeUInt8(side, at);
    entries.writeUInt8(side, at + 1);
    entries.writeUInt8(0, at + 2); // 调色板数，真彩为 0
    entries.writeUInt8(0, at + 3); // reserved
    entries.writeUInt16LE(1, at + 4); // planes
    entries.writeUInt16LE(32, at + 6); // 位深
    entries.writeUInt32LE(data.length, at + 8);
    entries.writeUInt32LE(offset, at + 12);
    offset += data.length;
  });

  return Buffer.concat([header, entries, ...images]);
}
