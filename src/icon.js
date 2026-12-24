// Draws the page's icon when the engine can't: WebKitGTK takes in only bitmap
// ones, and both engines refuse ICO files whose directory has another size
// than the PNG image in them. Called as an async function's body; returns the
// icon as a base64 PNG of 64 by 64 pixels, or "".

const SIZE = 64;

const isSvg = (link) =>
    link.type === "image/svg+xml" || /^data:image\/svg|\.svg($|[?#])/i.test(link.href);

const svg = async (url) => {
    const image = new Image(SIZE, SIZE);
    image.crossOrigin = "anonymous";
    image.src = url;
    await image.decode();
    return image;
};

// The largest PNG image in an ICO file, or else the file as it is.
const unpack = (buffer) => {
    const data = new DataView(buffer);
    let best = buffer;
    if (data.byteLength < 6 || data.getUint32(0) !== 0x00000100) return best;
    let largest = 0;
    for (let i = 0; i < data.getUint16(4, true); i++) {
        const size = data.getUint32(6 + 16 * i + 8, true);
        const start = data.getUint32(6 + 16 * i + 12, true);
        if (size > largest && data.getUint32(start) === 0x89504e47) {
            largest = size;
            best = buffer.slice(start, start + size);
        }
    }
    return best;
};

const bitmap = async (url) => {
    const response = await fetch(url);
    if (!response.ok) throw new Error("no icon");
    return createImageBitmap(new Blob([unpack(await response.arrayBuffer())]));
};

const links = [...document.querySelectorAll('link[rel~="icon" i][href]')];
const icons = links.map((link) => () => (isSvg(link) ? svg(link.href) : bitmap(link.href)));
if (!links.length) icons.push(() => bitmap(new URL("/favicon.ico", location.href).href));
for (const icon of icons) {
    try {
        const image = await icon();
        const canvas = document.createElement("canvas");
        canvas.width = canvas.height = SIZE;
        const scale = SIZE / Math.max(image.width, image.height);
        const [width, height] = [image.width * scale, image.height * scale];
        const context = canvas.getContext("2d");
        context.imageSmoothingQuality = "high";
        context.drawImage(image, (SIZE - width) / 2, (SIZE - height) / 2, width, height);
        return canvas.toDataURL("image/png").split(",")[1];
    } catch {
        // Try the next one.
    }
}
return "";
