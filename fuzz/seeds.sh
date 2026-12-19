#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
# SPDX-License-Identifier: GPL-3.0-only

# Writes the inputs fuzzing starts from to fuzz/corpus/: small made-up files in
# the shapes real ones have. In a script since a formatter would rewrite them,
# and some are broken on purpose.
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p corpus/{feed,fields,chapters,transcript}

cat >corpus/feed/podcast <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" xmlns:podcast="https://podcastindex.org/namespace/1.0" xmlns:content="http://purl.org/rss/1.0/modules/content/" xmlns:atom="http://www.w3.org/2005/Atom">
<channel>
<title>Made Up Radio</title><link>https://example.com/</link>
<atom:link href="https://example.com/feed" rel="self" type="application/rss+xml"/>
<itunes:image href="https://example.com/art.jpg"/>
<podcast:guid>917393e3-1b1e-5cef-ace4-edaa54e1f810</podcast:guid>
<podcast:medium>podcast</podcast:medium><podcast:locked owner="a@example.com">yes</podcast:locked>
<item><title>Episode &amp; one</title><guid isPermaLink="false">ep-1</guid>
<link>https://example.com/1</link><pubDate>Tue, 03 Nov 2026 10:00:00 GMT</pubDate>
<enclosure url="https://example.com/1.mp3" type="audio/mpeg" length="12345"/>
<itunes:duration>1:02:03</itunes:duration><itunes:season>2</itunes:season><itunes:episode>7</itunes:episode>
<podcast:chapters url="/1.json" type="application/json+chapters"/>
<podcast:transcript url="1.vtt" type="text/vtt" language="en" rel="captions"/>
<podcast:alternateEnclosure type="video/mp4" length="99" bitrate="128000.5" height="1080" title="HD"><podcast:source uri="https://example.com/1.mp4"/><podcast:source uri="ipfs://x"/></podcast:alternateEnclosure>
<podcast:person role="host">Ann</podcast:person><podcast:value type="lightning"/>
<content:encoded><![CDATA[<p>Notes <a href="../x">link</a><script>bad()</script><img src="t.gif" width="1" height="1"></p>]]></content:encoded>
</item></channel></rss>
EOF

cat >corpus/feed/rss <<'EOF'
<rss version="0.91"><channel><title>Old &lt;b&gt;news&lt;/b&gt;</title><link>https://example.com/</link>
<image><url>https://example.com/i.png</url></image>
<item><title>A &amp;amp; B</title><link>javascript:alert(1)</link><description>&lt;p onclick="x"&gt;hi &amp;nbsp; there</description></item>
<item><description>No title</description><pubDate>yesterday</pubDate></item></channel></rss>
EOF

cat >corpus/feed/rdf <<'EOF'
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns="http://purl.org/rss/1.0/" xmlns:dc="http://purl.org/dc/elements/1.1/"><channel rdf:about="https://example.com/"><title>RDF</title><link>https://example.com/</link></channel><item rdf:about="https://example.com/1"><title>One</title><link>https://example.com/1</link><dc:date>2026-11-03T10:00:00Z</dc:date></item></rdf:RDF>
EOF

cat >corpus/feed/atom <<'EOF'
<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xml:base="https://example.com/"><title type="html">At&lt;i&gt;om&lt;/i&gt;</title><id>urn:f</id><updated>2026-11-01T00:00:00Z</updated><logo>/l.png</logo>
<entry><title type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml">Pos<b>t</b></div></title><id>urn:1</id><link href="/1"/><link rel="enclosure" type="audio/ogg" href="1.ogg" length="5"/><updated>2026-11-01T00:00:00+14:00</updated><author><name>Chris</name></author><content type="html">&lt;table&gt;&lt;td&gt;&lt;svg&gt;&lt;style&gt;x</content></entry></feed>
EOF

cat >corpus/feed/json <<'EOF'
{"version":"https://jsonfeed.org/version/1.1","title":"JSON","home_page_url":"https://example.com/","icon":"i.png","items":[{"id":"1","url":"https://example.com/1","title":"One","content_html":"<p>x</p>","date_published":"2026-11-01T00:00:00Z","attachments":[{"url":"https://example.com/1.mp3","mime_type":"audio/mpeg","size_in_bytes":9,"duration_in_seconds":61}]}]}
EOF

# An entity that expands, a namespace nobody declared, and an early end.
cat >corpus/feed/broken <<'EOF'
<!DOCTYPE rss [<!ENTITY a "aaaaaaaa"><!ENTITY b "&a;&a;&a;&a;">]><rss version="2.0"><channel><title>&b;&b;</title><item><x:y>&nbsp;</x:y><guid>1</guid><description><![CDATA[<<p
EOF

# A value a line, in the order of targets/fields.rs.
cat >corpus/fields/podcast <<'EOF'
Made <b>Up</b> Radio
https://example.com/
/art.jpg
podcast
Episode &amp; one
https://example.com/1
ep-1
Tue, 03 Nov 2026 10:00:00 GMT
<p>Notes <a href="../x">link</a><script>bad()</script>
https://example.com/1.mp3
audio/mpeg
12345
1:02:03
2
7
/1.json
1.vtt
text/vtt
en
video/mp4
99
128000.5
1080
HD
https://example.com/1.mp4
EOF

cat >corpus/chapters/one <<'EOF'
{"version":"1.2.0","chapters":[{"startTime":0,"title":"Intro"},{"startTime":61.5,"endTime":90,"title":"News","img":"a.jpg","url":"https://example.com/"},{"startTime":30,"toc":false,"img":"https://example.com/b.jpg"}]}
EOF
cat >corpus/chapters/odd <<'EOF'
{"chapters":[{"startTime":-1},{"startTime":1e308,"endTime":0},{"startTime":"12","title":null},{}]}
EOF

cat >corpus/transcript/json <<'EOF'
0{"version":"1.0.0","segments":[{"speaker":"Ann","startTime":0.5,"endTime":0.75,"body":"Hello"},{"speaker":"Ann","startTime":0.75,"endTime":1.5,"body":"there."},{"startTime":2,"body":"No end"}]}
EOF
cat >corpus/transcript/vtt <<'EOF'
1WEBVTT - made up

NOTE a comment

1
00:00.000 --> 00:01.500 align:start
<v Ann>Hi, <i>you</i> &amp; all.

01:00:00.000 --> 01:00:02.000
- Two
- speakers
EOF
cat >corpus/transcript/srt <<'EOF'
21
00:00:01,000 --> 00:00:02,500
Ann: Hello.

2
00:00:02,500 --> 00:00:01,000
backwards
EOF
cat >corpus/transcript/html <<'EOF'
3<cite>Ann:</cite><time>0:05</time><p>Hello <b>there</b></p><cite>Bob:</cite><p>Hi
EOF
cat >corpus/transcript/text <<'EOF'
4Ann: just words.

And more.
EOF
