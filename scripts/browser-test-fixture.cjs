/** Local browser tasks with independently verifiable effects and no real accounts. */
function browserTasks() {
  const counts = { submissions: 0, downloads: 0 };
  const page = (response, body) => response.writeHead(200, { "Content-Type": "text/html; charset=utf-8" }).end(body);
  return {
    counts,
    handle(request, response) {
      const path = new URL(request.url, "http://localhost").pathname;
      switch (path) {
        case "/login-task":
          page(response, `<title>Login task</title><button onclick="window.open('/login-popup','login','popup,width=560,height=380')">Open login</button><p id="result">Signed out</p>
            <script>window.addEventListener("message", ({origin,data}) => {
              if (origin === location.origin && data === "signed-in") document.querySelector("#result").textContent = "Signed in successfully";
            });</script>`);
          return true;
        case "/login-popup":
          page(response, `<title>Login popup</title><button onclick="fetch('/complete-login',{method:'POST'}).then(() => {
            window.opener.postMessage('signed-in', location.origin); window.close();
          })">Confirm login</button>`);
          return true;
        case "/login-siblings":
          page(response, `<title>Actual opener</title><button onclick="window.open('/sibling-a', 'loginA', 'popup'); window.open('/sibling-b', 'loginB', 'popup')">Open both</button>`);
          return true;
        case "/sibling-a":
        case "/sibling-b":
          page(response, '<title>' + path.slice(1) + '</title>');
          return true;
        case "/complete-login":
          counts.submissions++;
          response.writeHead(204).end();
          return true;
        case "/download-task":
          response.setHeader("Set-Cookie", "download_fixture=1; Path=/; HttpOnly; SameSite=Lax");
          page(response, '<title>Download task</title><a href="/download-report">Download report</a>');
          return true;
        case "/download-race":
          page(response, '<title>Download race</title><button>Do nothing</button><a href="/delayed-report">Download report</a>');
          return true;
        case "/delayed-report":
          setTimeout(() => response.writeHead(200, {
            "Content-Type": "text/plain",
            "Content-Disposition": 'attachment; filename="same.txt"',
          }).end("AIClaw receipt fixture\n"), 250);
          return true;
        case "/cancel-task":
          page(response, '<title>Cancel task</title><a href="/download-slow">Download slow report</a>');
          return true;
        case "/download-slow":
          response.writeHead(200, {
            "Content-Type": "text/plain",
            "Content-Length": "50000",
            "Content-Disposition": 'attachment; filename="slow.txt"',
            "X-Content-Type-Options": "nosniff",
          });
          response.write("x".repeat(4096));
          return true;
        case "/download-report":
          if (!request.headers.cookie?.includes("download_fixture=1")) {
            response.writeHead(403).end("Missing browser session");
            return true;
          }
          counts.downloads++;
          response.writeHead(200, {
            "Content-Type": "text/plain",
            "Content-Disposition": 'attachment; filename="receipt.txt"',
          }).end("AIClaw receipt fixture\n");
          return true;
        default:
          return false;
      }
    },
  };
}

function downloadReceipt(text) {
  const line = text.split("\n").find(line => line.startsWith('{"filename":'));
  return line ? JSON.parse(line) : undefined;
}

module.exports = { browserTasks, downloadReceipt };
