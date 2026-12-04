# MCPdef's image with loregraph's `lore` in it. loregraph speaks MCP over
# stdio, so MCPdef runs `lore mcp` as its own child process, and the binary has
# to be in MCPdef's image. Both are static binaries on distroless images that
# run as uid 65532, so the one copied in runs as it does in its own image.
FROM mancube/loregraph:v0.2.0 AS lore

FROM mancube/mcpdef:v0.4.0
COPY --from=lore /usr/local/bin/lore /usr/local/bin/lore
