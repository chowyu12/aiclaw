// Render static vector drawings only in an <img>. Never insert file markup into the app DOM.
const ns = "http://www.w3.org/2000/svg";
const shapes = new Set(("svg g defs title desc path rect circle ellipse line polygon polyline " +
  "text tspan textPath use symbol clipPath mask marker pattern linearGradient radialGradient stop").split(" "));
const attributes = new Set(("id viewBox preserveAspectRatio x y x1 y1 x2 y2 width height d points " +
  "r rx ry cx cy fx fy dx dy transform opacity fill fill-opacity fill-rule color stroke stroke-width " +
  "stroke-opacity stroke-linecap stroke-linejoin stroke-dasharray stroke-dashoffset stroke-miterlimit " +
  "clip-path clip-rule clipPathUnits mask maskUnits maskContentUnits offset stop-color stop-opacity " +
  "gradientTransform gradientUnits spreadMethod font-size font-family font-weight font-style " +
  "text-anchor dominant-baseline letter-spacing textLength startOffset vector-effect " +
  "marker-start marker-mid marker-end markerWidth markerHeight orient refX refY patternUnits patternTransform").split(" "));

export function svgPreview(src: string): string | null {
  if (!src || src.length > 512 * 1024 || /<!DOCTYPE|<!ENTITY|<\?xml-stylesheet/i.test(src)) return null;
  const doc = new window.DOMParser().parseFromString(src, "image/svg+xml");
  const root = doc.documentElement;
  if (root.localName !== "svg" || root.namespaceURI !== ns || doc.querySelector("parsererror")) return null;
  for (const element of Array.from(doc.getElementsByTagName("*"))) {
    if (element.namespaceURI !== ns || !shapes.has(element.localName)) return null;
    for (const attr of Array.from(element.attributes)) {
      if (attr.namespaceURI === "http://www.w3.org/2000/xmlns/") continue;
      if (attr.name === "href" || attr.name === "xlink:href") {
        if (!/^#[^\s#]+$/.test(attr.value)) return null;
      } else if (!attributes.has(attr.name)) {
        element.removeAttributeNode(attr);
      } else if (/url\s*\(/i.test(attr.value) && !/^url\(#[\w.:-]+\)$/.test(attr.value.trim())) {
        return null;
      }
    }
  }
  return "data:image/svg+xml;charset=utf-8," + encodeURIComponent(new window.XMLSerializer().serializeToString(root));
}
