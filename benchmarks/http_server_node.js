// Fair HTTP Server Counterpart: Node.js v22 built-in `http` module (Keep-Alive enabled by default)
const http = require("http");

const server = http.createServer((req, res) => {
  const url = new URL(req.url, "http://127.0.0.1");
  if (url.pathname === "/price") {
    const qty = parseInt(url.searchParams.get("qty") || "0", 10);
    const unit = parseInt(url.searchParams.get("unit") || "0", 10);
    const body = JSON.stringify({ total: qty * unit });
    res.writeHead(200, {
      "Content-Type": "application/json",
      "Content-Length": Buffer.byteLength(body),
      "Connection": "keep-alive",
    });
    res.end(body);
    return;
  }
  res.writeHead(200, { "Content-Type": "application/json" });
  res.end('{"status":"ok"}');
});

server.keepAliveTimeout = 60000;
server.listen(18081, "127.0.0.1", () => {
  console.log("Node.js HTTP Server listening on http://127.0.0.1:18081");
});
