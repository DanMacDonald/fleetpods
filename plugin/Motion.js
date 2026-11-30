.pragma library
function duration(style, ms) { return typeof style.duration === "function" ? style.duration(ms) : ms }
