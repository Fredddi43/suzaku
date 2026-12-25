import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

function parsePngInfo(bytes) {
	assert.ok(bytes.length >= 33, "PNG buffer too short");
	assert.ok(bytes.subarray(0, 8).equals(PNG_SIGNATURE), "invalid PNG signature");
	assert.equal(bytes.subarray(12, 16).toString("ascii"), "IHDR", "first chunk must be IHDR");
	const width = bytes.readUInt32BE(16);
	const height = bytes.readUInt32BE(20);
	const bitDepth = bytes[24];
	const colorType = bytes[25];

	let hasTransparencyChunk = false;
	let offset = 8;
	while (offset + 12 <= bytes.length) {
		const chunkLen = bytes.readUInt32BE(offset);
		const chunkType = bytes.subarray(offset + 4, offset + 8).toString("ascii");
		if (chunkType === "tRNS") {
			hasTransparencyChunk = true;
		}
		offset += 12 + chunkLen;
		if (chunkType === "IEND") {
			break;
		}
	}

	return { width, height, bitDepth, colorType, hasTransparencyChunk };
}

function parseWebpDimensions(bytes) {
	assert.ok(bytes.length >= 30, "WebP buffer too short");
	assert.equal(bytes.subarray(0, 4).toString("ascii"), "RIFF");
	assert.equal(bytes.subarray(8, 12).toString("ascii"), "WEBP");
	const chunk = bytes.subarray(12, 16).toString("ascii");
	if (chunk === "VP8L") {
		assert.equal(bytes[20], 0x2f, "invalid VP8L signature");
		const bits = bytes.readUInt32LE(21);
		const width = (bits & 0x3fff) + 1;
		const height = ((bits >> 14) & 0x3fff) + 1;
		return { width, height };
	}
	if (chunk === "VP8X") {
		const width = 1 + (bytes[24] | (bytes[25] << 8) | (bytes[26] << 16));
		const height = 1 + (bytes[27] | (bytes[28] << 8) | (bytes[29] << 16));
		return { width, height };
	}
	if (chunk === "VP8 ") {
		const width = bytes.readUInt16LE(26) & 0x3fff;
		const height = bytes.readUInt16LE(28) & 0x3fff;
		return { width, height };
	}
	assert.fail(`unsupported WebP chunk: ${chunk}`);
}

test("iOS AppIcon asset catalog defines opaque 1024x1024 RGB light and dark icons", () => {
	const appIconDir = new URL("../ios/NitroUI/Assets.xcassets/AppIcon.appiconset/", import.meta.url);
	const contents = JSON.parse(readFileSync(new URL("Contents.json", appIconDir), "utf8"));

	assert.equal(contents.info?.author, "xcode");
	assert.equal(contents.info?.version, 1);
	assert.ok(Array.isArray(contents.images), "images array required");

	const lightEntry = contents.images.find(
		(img) =>
			img.idiom === "universal" &&
			img.platform === "ios" &&
			img.size === "1024x1024" &&
			!img.appearances,
	);
	const darkEntry = contents.images.find(
		(img) =>
			img.idiom === "universal" &&
			img.platform === "ios" &&
			img.size === "1024x1024" &&
			Array.isArray(img.appearances) &&
			img.appearances.some((a) => a.appearance === "luminosity" && a.value === "dark"),
	);

	assert.ok(lightEntry?.filename, "missing default light 1024x1024 AppIcon entry");
	assert.ok(darkEntry?.filename, "missing dark appearance 1024x1024 AppIcon entry");
	assert.notEqual(lightEntry.filename, darkEntry.filename);

	const lightBytes = readFileSync(new URL(lightEntry.filename, appIconDir));
	const darkBytes = readFileSync(new URL(darkEntry.filename, appIconDir));
	assert.ok(!lightBytes.equals(darkBytes), "light and dark icons must differ");

	for (const [label, bytes] of [
		[lightEntry.filename, lightBytes],
		[darkEntry.filename, darkBytes],
	]) {
		const info = parsePngInfo(bytes);
		assert.equal(info.width, 1024, `${label} width must be 1024`);
		assert.equal(info.height, 1024, `${label} height must be 1024`);
		assert.equal(info.bitDepth, 8, `${label} must be 8-bit`);
		assert.equal(info.colorType, 2, `${label} must be opaque RGB (colorType 2, no alpha)`);
		assert.equal(info.hasTransparencyChunk, false, `${label} must not contain tRNS chunk`);
	}

	const masterLight = readFileSync(
		new URL("../../assets/icons/suzaku-icon-light.png", import.meta.url),
	);
	const masterDark = readFileSync(
		new URL("../../assets/icons/suzaku-icon-dark.png", import.meta.url),
	);
	assert.ok(masterLight.equals(lightBytes), "iOS light icon matches master light PNG");
	assert.ok(masterDark.equals(darkBytes), "iOS dark icon matches master dark PNG");
});

test("Android adaptive icon and density mipmap launcher PNGs are wired and sized", () => {
	const resDir = new URL("../android/app/src/main/res/", import.meta.url);
	const adaptiveXml = readFileSync(new URL("mipmap-anydpi/ic_launcher.xml", resDir), "utf8");
	assert.match(adaptiveXml, /@drawable\/ic_launcher_background/);
	assert.match(adaptiveXml, /@drawable\/suzaku_launcher/);
	assert.match(adaptiveXml, /@drawable\/suzaku_mono/);

	const bgXml = readFileSync(new URL("drawable/ic_launcher_background.xml", resDir), "utf8");
	assert.match(bgXml, /<gradient/);

	const monoXml = readFileSync(new URL("drawable/suzaku_mono.xml", resDir), "utf8");
	assert.match(monoXml, /<vector/);
	assert.match(monoXml, /android:pathData=/);

	const fgBytes = readFileSync(new URL("drawable-nodpi/suzaku_launcher.webp", resDir));
	assert.deepEqual(parseWebpDimensions(fgBytes), { width: 432, height: 432 });

	const mipmaps = [
		["mipmap-mdpi/ic_launcher.png", 48],
		["mipmap-hdpi/ic_launcher.png", 72],
		["mipmap-xhdpi/ic_launcher.png", 96],
		["mipmap-xxhdpi/ic_launcher.png", 144],
		["mipmap-xxxhdpi/ic_launcher.png", 192],
	];
	for (const [relPath, expected] of mipmaps) {
		const info = parsePngInfo(readFileSync(new URL(relPath, resDir)));
		assert.equal(info.width, expected, `${relPath} width`);
		assert.equal(info.height, expected, `${relPath} height`);
	}
});

test("Website light/dark favicons and opaque Apple touch icon exist with exact dimensions", () => {
	const webAssetsDir = new URL("../../website/assets/", import.meta.url);
	for (const [name, size] of [
		["favicon-32.png", 32],
		["favicon-dark-32.png", 32],
		["favicon-192.png", 192],
	]) {
		const info = parsePngInfo(readFileSync(new URL(name, webAssetsDir)));
		assert.equal(info.width, size, `${name} width`);
		assert.equal(info.height, size, `${name} height`);
	}
	const appleTouch = parsePngInfo(readFileSync(new URL("apple-touch-icon.png", webAssetsDir)));
	assert.equal(appleTouch.width, 180);
	assert.equal(appleTouch.height, 180);
	assert.equal(appleTouch.colorType, 2, "apple-touch-icon.png must be opaque RGB");
	assert.equal(appleTouch.hasTransparencyChunk, false);
});

test("Browser extension MV3 icons exist with exact RGBA PNG dimensions", () => {
	const extIconsDir = new URL("../../extensions/browser/icons/", import.meta.url);
	for (const size of [16, 32, 48, 128]) {
		const name = `icon-${size}.png`;
		const info = parsePngInfo(readFileSync(new URL(name, extIconsDir)));
		assert.equal(info.width, size, `${name} width`);
		assert.equal(info.height, size, `${name} height`);
		assert.equal(info.bitDepth, 8, `${name} must be 8-bit`);
		assert.equal(info.colorType, 6, `${name} must be RGBA PNG`);
	}
});

test("Desktop light and dark squircle PNGs exist with exact RGBA PNG dimensions", () => {
	const desktopAssetsDir = new URL("../../crates/phoenix-desktop/assets/", import.meta.url);
	for (const size of [64, 256, 512]) {
		const lightBytes = readFileSync(new URL(`suzaku-icon-${size}.png`, desktopAssetsDir));
		const darkBytes = readFileSync(new URL(`suzaku-icon-dark-${size}.png`, desktopAssetsDir));
		assert.ok(!lightBytes.equals(darkBytes), `desktop ${size}px light and dark icons must differ`);
		for (const [label, bytes] of [
			[`suzaku-icon-${size}.png`, lightBytes],
			[`suzaku-icon-dark-${size}.png`, darkBytes],
		]) {
			const info = parsePngInfo(bytes);
			assert.equal(info.width, size, `${label} width`);
			assert.equal(info.height, size, `${label} height`);
			assert.equal(info.bitDepth, 8, `${label} must be 8-bit`);
			assert.equal(info.colorType, 6, `${label} must be RGBA PNG`);
		}
	}
});
