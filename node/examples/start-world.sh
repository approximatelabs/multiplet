#!/bin/sh
# Startup script of examples/shared-world.yaml. Start the world's server here,
# listening on 25565. This stand-in serves one page on that port so the fleet's
# reachability can be checked before a real server is installed.
set -eu
mkdir -p /tmp/world
printf 'world on %s\n' "$(hostname)" > /tmp/world/index.html
exec node -e 'const http=require("http"),fs=require("fs");http.createServer((_,res)=>{res.writeHead(200,{"content-type":"text/plain"});fs.createReadStream("/tmp/world/index.html").pipe(res);}).listen(25565,"0.0.0.0");'
