const LOCAL_PREFIX: &str = "/~/";
const MAXIMUM_VARIANT_HEIGHT: u32 = 720;
const BLOCKING_ATTRIBUTES: [&str; 3] =
    ["CAN-BLOCK-RELOAD", "CAN-SKIP-UNTIL", "CAN-SKIP-DATERANGES"];
const FAIRPLAY_KEY_FORMAT: &str = "com.apple.streamingkeydelivery";
const UNSUPPORTED_CODECS: [&str; 4] = ["dvh1", "dvhe", "av01", "vp09"];
const MEDIA_TAG: &str = "#EXT-X-MEDIA:";
const HEVC_CODECS: [&str; 2] = ["hvc1", "hev1"];
const VIDEO_CODECS: [&str; 4] = ["avc1", "avc3", "hvc1", "hev1"];
const DOLBY_AUDIO_CODECS: [&str; 2] = ["ac-3", "ec-3"];
const UNSIZED_VARIANT_BANDWIDTH: u64 = 3_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scheme {
    Http,
    Https,
    YouTube,
}

impl Scheme {
    const ALL: [Self; 3] = [Self::Http, Self::Https, Self::YouTube];

    fn name(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::YouTube => "mlhls",
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Self::Http | Self::YouTube => 80,
            Self::Https => 443,
        }
    }

    fn split(url: &str) -> Option<(Self, &str)> {
        let (name, rest) = url.split_once("://")?;
        let scheme = Self::ALL.into_iter().find(|scheme| scheme.name() == name)?;
        Some((scheme, rest))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remote {
    pub(crate) scheme: Scheme,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) target: String,
}

impl Remote {
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let (scheme, rest) = Scheme::split(url)?;
        let rest = rest.split('#').next()?;
        let (authority, target) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let authority = authority.rsplit('@').next()?;
        let (host, port) = split_authority(authority, scheme.default_port())?;
        if host.is_empty() {
            return None;
        }
        Some(Self {
            scheme,
            host,
            port,
            target: if target.starts_with('/') {
                target.to_owned()
            } else {
                format!("/{target}")
            },
        })
    }

    pub(crate) fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == self.scheme.default_port() {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    pub(crate) fn connect_target(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{host}:{}", self.port)
    }

    pub(crate) fn url(&self) -> String {
        format!(
            "{}://{}{}",
            self.scheme.name(),
            self.authority(),
            self.target
        )
    }

    pub(crate) fn local_path(&self) -> String {
        format!(
            "{LOCAL_PREFIX}{}/{}{}",
            self.scheme.name(),
            self.authority(),
            self.target
        )
    }
}

fn split_authority(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(port) => port.parse().ok()?,
            None if after.is_empty() => default_port,
            None => return None,
        };
        return Some((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_owned(), port.parse().ok()?)),
        None => Some((authority.to_owned(), default_port)),
    }
}

pub(crate) fn local_path(url: &str) -> Option<String> {
    Remote::parse(url).map(|remote| remote.local_path())
}

pub(crate) fn remote_for_local(path: &str) -> Option<Remote> {
    let rest = path.strip_prefix(LOCAL_PREFIX)?;
    let (scheme, rest) = rest.split_once('/')?;
    Remote::parse(&format!("{scheme}://{rest}"))
}

pub(crate) fn is_playlist(content_type: Option<&str>, body: &[u8]) -> bool {
    content_type.is_some_and(|value| value.to_ascii_lowercase().contains("mpegurl"))
        || body.starts_with(b"#EXTM3U")
}

pub(crate) fn is_fairplay(text: &str) -> bool {
    text.lines()
        .filter(|line| line.starts_with("#EXT-X-KEY:") || line.starts_with("#EXT-X-SESSION-KEY:"))
        .any(|line| {
            attributes(tag_value(line))
                .iter()
                .any(|(name, value)| *name == "KEYFORMAT" && unquote(value) == FAIRPLAY_KEY_FORMAT)
        })
}

const MEDIA_SEQUENCE_TAG: &str = "#EXT-X-MEDIA-SEQUENCE:";
const DISCONTINUITY_SEQUENCE_TAG: &str = "#EXT-X-DISCONTINUITY-SEQUENCE:";
const DISCONTINUITY_TAG: &str = "#EXT-X-DISCONTINUITY";
const BYTE_RANGE_TAG: &str = "#EXT-X-BYTERANGE:";
const SEGMENT_TAGS: [&str; 6] = [
    "#EXTINF:",
    BYTE_RANGE_TAG,
    DISCONTINUITY_TAG,
    "#EXT-X-PROGRAM-DATE-TIME:",
    "#EXT-X-GAP",
    "#EXT-X-BITRATE:",
];

pub(crate) fn trim_to(text: &str, start_seconds: f64) -> Option<(String, f64)> {
    if start_seconds <= 0.0 || !text.contains("#EXTINF:") || !text.contains("#EXT-X-ENDLIST") {
        return None;
    }
    let mut header = Vec::new();
    let mut body = Vec::new();
    let mut pending = Vec::new();
    let mut duration = 0.0;
    let mut skipped_seconds = 0.0;
    let mut skipped_segments = 0_u64;
    let mut skipped_discontinuities = 0_u64;
    let mut kept_segments = 0_u64;
    let mut media_sequence = 0;
    let mut discontinuity_sequence = None;
    let mut previous_range = None;
    for line in text.lines().map(|line| line.trim_end_matches('\r')) {
        if let Some(value) = line.strip_prefix(MEDIA_SEQUENCE_TAG) {
            media_sequence = value.trim().parse::<u64>().unwrap_or(0);
            continue;
        }
        if let Some(value) = line.strip_prefix(DISCONTINUITY_SEQUENCE_TAG) {
            discontinuity_sequence = value.trim().parse::<u64>().ok();
            continue;
        }
        if SEGMENT_TAGS.iter().any(|tag| line.starts_with(tag)) {
            if let Some(value) = line.strip_prefix("#EXTINF:") {
                duration = value
                    .split(',')
                    .next()
                    .and_then(|seconds| seconds.trim().parse::<f64>().ok())
                    .unwrap_or(0.0);
            }
            pending.push(line.to_owned());
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            if kept_segments == 0 {
                header.push(line.to_owned());
            } else {
                body.push(line.to_owned());
            }
            continue;
        }
        let range = pending
            .iter()
            .find_map(|tag| tag.strip_prefix(BYTE_RANGE_TAG))
            .map(|value| ByteRange::parse(line, value, previous_range.as_ref()));
        if kept_segments == 0 && skipped_seconds + duration <= start_seconds {
            skipped_seconds += duration;
            skipped_segments += 1;
            skipped_discontinuities += pending
                .iter()
                .filter(|tag| tag.starts_with(DISCONTINUITY_TAG))
                .count() as u64;
        } else {
            if kept_segments == 0
                && let Some(range) = &range
            {
                let resolved = format!("{BYTE_RANGE_TAG}{}", range.as_ref()?.value());
                if let Some(tag) = pending
                    .iter_mut()
                    .find(|tag| tag.starts_with(BYTE_RANGE_TAG))
                {
                    *tag = resolved;
                }
            }
            kept_segments += 1;
            body.append(&mut pending);
            body.push(line.to_owned());
        }
        previous_range = range.flatten();
        pending.clear();
        duration = 0.0;
    }
    if kept_segments == 0 || skipped_segments == 0 {
        return None;
    }
    let mut sequences = vec![format!(
        "{MEDIA_SEQUENCE_TAG}{}",
        media_sequence + skipped_segments
    )];
    if discontinuity_sequence.is_some() || skipped_discontinuities > 0 {
        sequences.push(format!(
            "{DISCONTINUITY_SEQUENCE_TAG}{}",
            discontinuity_sequence.unwrap_or(0) + skipped_discontinuities
        ));
    }
    let first = header
        .iter()
        .position(|line| line.starts_with("#EXTM3U"))
        .map_or(0, |index| index + 1);
    header.splice(first..first, sequences);
    header.append(&mut body);
    header.push(String::new());
    Some((header.join("\n"), skipped_seconds))
}

#[derive(Debug, PartialEq, Eq)]
struct ByteRange<'a> {
    uri: &'a str,
    length: u64,
    start: u64,
    end: u64,
}

impl<'a> ByteRange<'a> {
    fn parse(uri: &'a str, value: &str, previous: Option<&Self>) -> Option<Self> {
        let (length, start) = match value.trim().split_once('@') {
            Some((length, start)) => (length, start.parse().ok()?),
            None => (
                value.trim(),
                previous.filter(|previous| previous.uri == uri)?.end,
            ),
        };
        let length = length.parse().ok()?;
        Some(Self {
            uri,
            length,
            start,
            end: start.checked_add(length)?,
        })
    }

    fn value(&self) -> String {
        format!("{}@{}", self.length, self.start)
    }
}

const CONDENSED_TAG: &str = "#YT-EXT-CONDENSED-URL:";

pub(crate) fn expand_condensed(text: &str) -> Option<String> {
    let tag = text.lines().find(|line| line.starts_with(CONDENSED_TAG))?;
    let attributes = attributes(tag_value(tag.trim_end_matches('\r')));
    let value = |wanted: &str| {
        attributes
            .iter()
            .find(|(name, _)| *name == wanted)
            .map(|(_, value)| unquote(value))
            .filter(|value| !value.is_empty())
    };
    let base = value("BASE-URI")?.trim_end_matches('/');
    let names: Vec<&str> = value("PARAMS")?.split(',').map(str::trim).collect();
    let prefix = value("PREFIX")?;
    let mut output = String::with_capacity(text.len() * 2);
    for line in text.lines().map(|line| line.trim_end_matches('\r')) {
        if line == tag.trim_end_matches('\r') {
            continue;
        }
        let values: Option<Vec<&str>> = line
            .strip_prefix(prefix)
            .map(|rest| rest.splitn(names.len(), '/').collect());
        match values.filter(|values| values.len() == names.len()) {
            Some(values) => {
                output.push_str(base);
                for (name, value) in names.iter().zip(values) {
                    for part in [name, value] {
                        output.push('/');
                        output.push_str(part);
                    }
                }
            }
            None => output.push_str(line),
        }
        output.push('\n');
    }
    Some(output)
}

pub(crate) fn is_live(text: &str) -> Option<bool> {
    text.contains("#EXTINF:")
        .then(|| !text.contains("#EXT-X-ENDLIST"))
}

pub(crate) fn describe(text: &str) -> String {
    let variants: Vec<String> = text
        .lines()
        .filter(|line| line.starts_with("#EXT-X-STREAM-INF:"))
        .map(|line| {
            attributes(tag_value(line.trim_end_matches('\r')))
                .into_iter()
                .filter(|(name, _)| matches!(*name, "RESOLUTION" | "CODECS" | "AUDIO"))
                .map(|(_, value)| unquote(value))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    if !variants.is_empty() {
        return format!("variants={variants:?}");
    }
    let count = |tag: &str| text.lines().filter(|line| line.starts_with(tag)).count();
    format!(
        "segments={} fragmented={} complete={} condensed={}",
        count("#EXTINF:"),
        count("#EXT-X-MAP:") > 0,
        count("#EXT-X-ENDLIST") > 0,
        count(CONDENSED_TAG) > 0
    )
}

pub(crate) fn rewrite(base: &Remote, text: &str) -> String {
    let filtered = filter_variants(text);
    let mut output = String::with_capacity(filtered.len() + 256);
    for line in filtered.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            output.push('\n');
            continue;
        }
        if line.starts_with("#EXT-X-SERVER-CONTROL:") {
            output.push_str(&without_blocking_reload(line));
        } else if line.starts_with('#') {
            output.push_str(&rewrite_tag_uri(base, line));
        } else {
            output.push_str(&localize(base, line));
        }
        output.push('\n');
    }
    output
}

pub(crate) fn localize(base: &Remote, uri: &str) -> String {
    let absolute = if Scheme::split(uri).is_some() {
        uri.to_owned()
    } else if let Some(rest) = uri.strip_prefix("//") {
        format!("{}://{rest}", base.scheme.name())
    } else if uri.starts_with('/') {
        format!("{}://{}{uri}", base.scheme.name(), base.authority())
    } else if climbs(uri) && !has_scheme(uri) {
        let path = base.target.split('?').next().unwrap_or("/");
        let directory = &path[..path.rfind('/').map_or(0, |index| index + 1)];
        format!(
            "{}://{}{directory}{uri}",
            base.scheme.name(),
            base.authority()
        )
    } else {
        return uri.to_owned();
    };
    let Some(mut remote) = Remote::parse(&absolute) else {
        return absolute;
    };
    if climbs(&remote.target) {
        remote.target = without_dot_segments(&remote.target);
    }
    remote.local_path()
}

fn split_path(target: &str) -> (&str, &str) {
    target.split_at(target.find(['?', '#']).unwrap_or(target.len()))
}

fn climbs(uri: &str) -> bool {
    split_path(uri).0.split('/').any(|segment| segment == "..")
}

fn has_scheme(uri: &str) -> bool {
    uri.split_once(':')
        .is_some_and(|(scheme, _)| !scheme.contains(['/', '?', '#']))
}

fn without_dot_segments(target: &str) -> String {
    let (path, query) = split_path(target);
    let mut kept = Vec::new();
    let mut segments = path.split('/').skip(1).peekable();
    while let Some(segment) = segments.next() {
        let last = segments.peek().is_none();
        match segment {
            ".." | "." => {
                if segment == ".." {
                    kept.pop();
                }
                if last {
                    kept.push("");
                }
            }
            _ => kept.push(segment),
        }
    }
    format!("/{}{query}", kept.join("/"))
}

fn rewrite_tag_uri(base: &Remote, line: &str) -> String {
    let Some(start) = line.find("URI=\"") else {
        return line.to_owned();
    };
    let value_start = start + "URI=\"".len();
    let Some(length) = line[value_start..].find('"') else {
        return line.to_owned();
    };
    let value_end = value_start + length;
    format!(
        "{}{}{}",
        &line[..value_start],
        localize(base, &line[value_start..value_end]),
        &line[value_end..]
    )
}

fn without_blocking_reload(line: &str) -> String {
    let kept: Vec<String> = attributes(tag_value(line))
        .into_iter()
        .filter(|(name, _)| !BLOCKING_ATTRIBUTES.contains(name))
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    format!("#EXT-X-SERVER-CONTROL:{}", kept.join(","))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum VariantKind {
    Video,
    Unknown,
    AudioOnly,
}

#[derive(Debug)]
struct Variant<'a> {
    tag: &'a str,
    uri: &'a str,
    audio_group: Option<&'a str>,
    decodable: bool,
    hevc: bool,
    kind: VariantKind,
    dolby_audio: bool,
    height: Option<u32>,
    bandwidth: u64,
}

impl Variant<'_> {
    fn cost(&self) -> (VariantKind, bool, bool, u8, u32, u64) {
        let (size, distance) = match self.height {
            Some(height) if height <= MAXIMUM_VARIANT_HEIGHT => {
                (0, MAXIMUM_VARIANT_HEIGHT - height)
            }
            None => (1, 0),
            Some(height) => (2, height),
        };
        let bandwidth = if self.height.is_none() && self.bandwidth <= UNSIZED_VARIANT_BANDWIDTH {
            UNSIZED_VARIANT_BANDWIDTH - self.bandwidth
        } else {
            self.bandwidth
        };
        (
            self.kind,
            self.hevc,
            self.dolby_audio,
            size,
            distance,
            bandwidth,
        )
    }
}

fn filter_variants(text: &str) -> String {
    if !text.contains("#EXT-X-STREAM-INF:") {
        return text.to_owned();
    }
    let lines: Vec<&str> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    let mut variants = Vec::new();
    let mut header = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if line.starts_with("#EXT-X-STREAM-INF:") {
            let uri = lines[index + 1..]
                .iter()
                .position(|candidate| !candidate.is_empty() && !candidate.starts_with('#'))
                .map(|offset| index + 1 + offset);
            if let Some(uri_index) = uri {
                variants.push(variant(line, lines[uri_index]));
                index = uri_index + 1;
                continue;
            }
        } else if !line.starts_with("#EXT-X-I-FRAME-STREAM-INF:") {
            header.push(line);
        }
        index += 1;
    }
    let Some(chosen) = variants
        .iter()
        .filter(|variant| variant.decodable)
        .min_by_key(|variant| variant.cost())
    else {
        return text.to_owned();
    };
    let mut output = String::with_capacity(text.len());
    let audio = chosen_audio(&header, chosen.audio_group);
    for line in header {
        if line.starts_with(MEDIA_TAG) && Some(line) != audio {
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    for line in [
        &without_missing_groups(chosen.tag, audio.is_some()),
        chosen.uri,
    ] {
        output.push_str(line);
        output.push('\n');
    }
    output
}

fn without_missing_groups(tag: &str, has_audio: bool) -> String {
    let kept: Vec<String> = attributes(tag_value(tag))
        .into_iter()
        .filter(|(name, value)| match *name {
            "AUDIO" => has_audio,
            "VIDEO" | "SUBTITLES" => false,
            "CLOSED-CAPTIONS" => *value == "NONE",
            _ => true,
        })
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    format!("#EXT-X-STREAM-INF:{}", kept.join(","))
}

fn chosen_audio<'a>(header: &[&'a str], group: Option<&str>) -> Option<&'a str> {
    let group = group?;
    let has = |line: &str, name: &str, wanted: &str| {
        attributes(tag_value(line))
            .iter()
            .any(|(key, value)| *key == name && unquote(value) == wanted)
    };
    header
        .iter()
        .copied()
        .filter(|line| {
            line.starts_with(MEDIA_TAG)
                && has(line, "TYPE", "AUDIO")
                && has(line, "GROUP-ID", group)
        })
        .min_by_key(|line| {
            (
                !has(line, "DEFAULT", "YES"),
                !has(line, "AUTOSELECT", "YES"),
            )
        })
}

fn variant<'a>(tag: &'a str, uri: &'a str) -> Variant<'a> {
    let attributes = attributes(tag_value(tag));
    let codecs = attributes
        .iter()
        .find(|(name, _)| *name == "CODECS")
        .map(|(_, value)| unquote(value).trim().to_ascii_lowercase())
        .filter(|codecs| !codecs.is_empty());
    let has_codec = |list: &[&str]| {
        codecs.as_deref().is_some_and(|codecs| {
            codecs
                .split(',')
                .any(|codec| list.iter().any(|prefix| codec.trim().starts_with(prefix)))
        })
    };
    let decodable = !has_codec(&UNSUPPORTED_CODECS);
    let hevc = has_codec(&HEVC_CODECS);
    let dolby_audio = has_codec(&DOLBY_AUDIO_CODECS);
    let bandwidth = attributes
        .iter()
        .find(|(name, _)| *name == "BANDWIDTH")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let audio_group = attributes
        .iter()
        .find(|(name, _)| *name == "AUDIO")
        .map(|(_, value)| unquote(value));
    let height = attributes
        .iter()
        .find(|(name, _)| *name == "RESOLUTION")
        .and_then(|(_, value)| value.split_once('x'))
        .and_then(|(width, height)| {
            let width = width.parse::<u32>().ok()?;
            let height = height.parse::<u32>().ok()?;
            (width > 0 && height > 0).then_some(height)
        });
    let kind = if has_codec(&VIDEO_CODECS) || (codecs.is_none() && height.is_some()) {
        VariantKind::Video
    } else if codecs.is_none() {
        VariantKind::Unknown
    } else {
        VariantKind::AudioOnly
    };
    Variant {
        tag,
        uri,
        audio_group,
        decodable,
        hevc,
        kind,
        dolby_audio,
        height,
        bandwidth,
    }
}

fn tag_value(line: &str) -> &str {
    line.split_once(':').map_or("", |(_, value)| value)
}

fn attributes(list: &str) -> Vec<(&str, &str)> {
    let mut attributes = Vec::new();
    let mut rest = list;
    while !rest.is_empty() {
        let Some((name, after)) = rest.split_once('=') else {
            break;
        };
        let (value, next) = if let Some(quoted) = after.strip_prefix('"') {
            match quoted.find('"') {
                Some(end) => {
                    let value_end = end + 2;
                    (&after[..value_end], &after[value_end..])
                }
                None => (after, ""),
            }
        } else {
            match after.find(',') {
                Some(end) => (&after[..end], &after[end..]),
                None => (after, ""),
            }
        };
        attributes.push((name.trim(), value));
        rest = next.strip_prefix(',').unwrap_or(next);
    }
    attributes
}

fn unquote(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn condensed_youtube_segments_are_expanded() {
        let text = "#EXTM3U\n#YT-EXT-CONDENSED-URL:BASE-URI=\"https://r1.example/videoplayback/id/a\",PARAMS=\"begin,len,sq\",PREFIX=\"s/\"\n#EXTINF:5,\ns/0/5000/1\n#EXTINF:5,\ns/5000/5000/2/file/seg.ts\n#EXTINF:5,\ns/short\n#EXT-X-ENDLIST\n";
        assert_eq!(
            expand_condensed(text).expect("condensed"),
            "#EXTM3U\n#EXTINF:5,\nhttps://r1.example/videoplayback/id/a/begin/0/len/5000/sq/1\n#EXTINF:5,\nhttps://r1.example/videoplayback/id/a/begin/5000/len/5000/sq/2/file/seg.ts\n#EXTINF:5,\ns/short\n#EXT-X-ENDLIST\n"
        );
        assert_eq!(expand_condensed("#EXTM3U\n#EXTINF:5,\na.ts\n"), None);
    }

    #[test]
    fn descriptions_name_formats_but_no_addresses() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"avc1.4d401f,mp4a.40.2\",RESOLUTION=640x360\nmlhls://localhost/secret\n";
        assert_eq!(
            describe(master),
            r#"variants=["avc1.4d401f,mp4a.40.2 640x360"]"#
        );
        assert_eq!(
            describe("#EXTM3U\n#EXTINF:5,\nhttps://secret/a.ts\n#EXT-X-ENDLIST\n"),
            "segments=1 fragmented=false complete=true condensed=false"
        );
    }

    #[test]
    fn urls_round_trip_through_local_paths() {
        for url in [
            "http://127.0.0.1:58539/master.m3u8?token=a",
            "https://cdn.example.com/v/1/index.m3u8",
            "http://[fe80::1]:8080/a.ts",
            "mlhls://localhost/itag/93/mediadata.m3u8",
        ] {
            let path = local_path(url).expect("local path");
            assert!(path.starts_with("/~/"));
            assert_eq!(remote_for_local(&path).expect("remote").url(), url);
        }
        let remote = Remote::parse("https://cdn.example.com/x").expect("remote");
        assert_eq!(remote.connect_target(), "cdn.example.com:443");
        assert_eq!(remote_for_local("/elsewhere"), None);
        assert_eq!(Remote::parse("ftp://host/x"), None);
    }

    #[test]
    fn playlist_uris_point_back_through_the_gateway() {
        let base = Remote::parse("http://127.0.0.1:5000/v/index.m3u8").expect("base");
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"/init.mp4\"\n#EXTINF:4,\nseg1.ts\n#EXTINF:4,\nhttps://cdn.example.com/seg2.ts\n#EXT-X-KEY:METHOD=AES-128,URI=\"//keys.example.com/k\"\n";
        let rewritten = rewrite(&base, text);
        assert!(rewritten.contains("#EXT-X-MAP:URI=\"/~/http/127.0.0.1:5000/init.mp4\""));
        assert!(rewritten.contains("\nseg1.ts\n"));
        assert!(rewritten.contains("\n/~/https/cdn.example.com/seg2.ts\n"));
        assert!(rewritten.contains("URI=\"/~/http/keys.example.com/k\""));
    }

    #[test]
    fn master_playlist_offers_only_the_best_h264_variant_up_to_720p() {
        let base = Remote::parse("http://127.0.0.1:5000/master.m3u8").expect("base");
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=854x480,CODECS=\"avc1.4d401f,mp4a.40.2\"\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS=\"avc1.640020,mp4a.40.2\"\nmid.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\"\nhigh.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720,CODECS=\"hvc1.2.4.L123.B0,mp4a.40.2\"\nhevc.m3u8\n#EXT-X-I-FRAME-STREAM-INF:URI=\"iframes.m3u8\"\n";
        let rewritten = rewrite(&base, text);
        assert!(!rewritten.contains("low.m3u8"));
        assert!(rewritten.contains("mid.m3u8"));
        assert!(!rewritten.contains("high.m3u8"));
        assert!(!rewritten.contains("hevc.m3u8"));
        assert!(!rewritten.contains("iframes"));
    }

    #[test]
    fn hevc_variants_play_when_no_h264_is_offered() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720,CODECS=\"hvc1.2.4.L123.B0,mp4a.40.2\"\nhevc.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=9000000,RESOLUTION=1920x1080,CODECS=\"hev1.1.6.L120.90,ac-3\"\nfull.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=9000000,RESOLUTION=1920x1080,CODECS=\"dvh1.05.06,ec-3\"\ndolby.m3u8\n";
        let filtered = filter_variants(text);
        assert!(filtered.contains("hevc.m3u8"));
        assert!(!filtered.contains("full.m3u8"));
        assert!(!filtered.contains("dolby.m3u8"));
    }

    #[test]
    fn master_playlist_with_one_large_variant_is_unchanged() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=1920x1080\nhigh.m3u8\n";
        assert_eq!(filter_variants(text), text);
    }

    #[test]
    fn variant_choice_prefers_playable_audio_and_modest_bandwidth() {
        let chosen = |variants: &[(&str, &str)]| {
            let text = variants
                .iter()
                .fold("#EXTM3U\n".to_owned(), |text, (attributes, uri)| {
                    format!("{text}#EXT-X-STREAM-INF:{attributes}\n{uri}\n")
                });
            let filtered = filter_variants(&text);
            assert_eq!(filtered.matches("#EXT-X-STREAM-INF:").count(), 1);
            filtered.lines().last().unwrap_or_default().to_owned()
        };
        assert_eq!(
            chosen(&[
                (
                    "BANDWIDTH=2000000,RESOLUTION=1280x720,CODECS=\"avc1.64001f,ec-3\"",
                    "dolby"
                ),
                (
                    "BANDWIDTH=5000000,RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\"",
                    "large"
                ),
                (
                    "BANDWIDTH=2500000,RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\"",
                    "small"
                ),
            ]),
            "small"
        );
        assert_eq!(
            chosen(&[
                ("BANDWIDTH=9000000,RESOLUTION=3840x2160", "4k"),
                ("BANDWIDTH=6000000,RESOLUTION=1920x1080", "1080p"),
            ]),
            "1080p"
        );
        assert_eq!(
            chosen(&[
                ("BANDWIDTH=64000,CODECS=\"mp4a.40.2\"", "audio"),
                ("BANDWIDTH=500000,CODECS=\"avc1.4d401e,mp4a.40.2\"", "low"),
                ("BANDWIDTH=2500000,CODECS=\"avc1.4d401f,mp4a.40.2\"", "mid"),
                ("BANDWIDTH=8000000,CODECS=\"avc1.640028,mp4a.40.2\"", "high"),
            ]),
            "mid"
        );
    }

    #[test]
    fn only_the_audio_that_plays_is_fetched() {
        let text = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Alternate\",DEFAULT=NO,AUTOSELECT=NO,URI=\"alt.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Main\",DEFAULT=YES,AUTOSELECT=YES\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"b\",NAME=\"Other\",DEFAULT=YES,URI=\"other.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",DEFAULT=YES,URI=\"subs.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720,AUDIO=\"a\",SUBTITLES=\"s\"\nvideo.m3u8\n";
        let filtered = filter_variants(text);
        assert_eq!(filtered.matches(MEDIA_TAG).count(), 1);
        assert!(filtered.contains("NAME=\"Main\""));
        assert!(filtered.contains("video.m3u8"));

        let separate = text.replace("DEFAULT=NO,AUTOSELECT=NO", "DEFAULT=YES,AUTOSELECT=YES");
        assert!(filter_variants(&separate).contains("alt.m3u8"));
    }

    #[test]
    fn blocking_reload_attributes_are_dropped() {
        let base = Remote::parse("http://h/x.m3u8").expect("base");
        let rewritten = rewrite(
            &base,
            "#EXTM3U\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0,CAN-SKIP-UNTIL=12.0\n",
        );
        assert!(rewritten.contains("#EXT-X-SERVER-CONTROL:PART-HOLD-BACK=1.0\n"));
    }

    #[test]
    fn vod_playlists_trim_to_the_start_position() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\na.ts\n#EXTINF:4.0,\nb.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\nc.ts\n#EXT-X-ENDLIST\n";
        let (trimmed, skipped) = trim_to(text, 9.0).expect("trimmed");
        assert_eq!(skipped, 8.0);
        assert!(trimmed.contains("#EXT-X-MEDIA-SEQUENCE:12\n"));
        assert!(trimmed.contains("#EXT-X-MAP:URI=\"init.mp4\"\n"));
        assert!(!trimmed.contains("a.ts") && !trimmed.contains("b.ts"));
        assert!(trimmed.contains("#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\nc.ts\n#EXT-X-ENDLIST"));
        assert_eq!(trim_to(text, 3.0), None);
        assert_eq!(trim_to(text, 40.0), None);
        assert_eq!(trim_to(&text.replace("#EXT-X-ENDLIST\n", ""), 9.0), None);
        assert_eq!(
            trim_to("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n", 9.0),
            None
        );
    }

    #[test]
    fn fairplay_keys_are_detected() {
        assert!(is_fairplay(
            "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n"
        ));
        assert!(!is_fairplay(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n"
        ));
        assert!(is_playlist(None, b"#EXTM3U\n"));
        assert!(is_playlist(Some("application/vnd.apple.mpegurl"), b""));
    }

    #[test]
    fn urls_split_into_authority_target_and_fragment() {
        let remote = Remote::parse("https://cdn.example?token=x%2Fy#frag").expect("query only");
        assert_eq!(remote.host, "cdn.example");
        assert_eq!(remote.target, "/?token=x%2Fy");
        let remote = Remote::parse("http://[fe80::1]:8080/a%20b.ts?x=/#frag").expect("IPv6");
        assert_eq!((remote.host.as_str(), remote.port), ("fe80::1", 8080));
        assert_eq!(remote.target, "/a%20b.ts?x=/");
        assert_eq!(Remote::parse("https://?x"), None);
    }

    #[test]
    fn references_above_the_root_stay_on_their_host() {
        let base = Remote::parse("https://host/a/master.m3u8?token=..%2F").expect("base");
        for (uri, local) in [
            ("../../seg.ts?sig=../x", "/~/https/host/seg.ts?sig=../x"),
            ("../b/seg.ts", "/~/https/host/b/seg.ts"),
            ("/c/../../seg.ts", "/~/https/host/seg.ts"),
            ("https://cdn/x/../../y.ts", "/~/https/cdn/y.ts"),
            ("//cdn.example/path", "/~/https/cdn.example/path"),
            ("seg.ts?back=../x", "seg.ts?back=../x"),
            ("b/seg.ts", "b/seg.ts"),
            ("skd://key/../x", "skd://key/../x"),
        ] {
            assert_eq!(localize(&base, uri), local);
        }
    }

    #[test]
    fn confirmed_video_beats_a_variant_without_codecs_or_usable_resolution() {
        let unknown = concat!(
            "#EXT-X-STREAM-INF:BANDWIDTH=64000\naudio.m3u8\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=128000,RESOLUTION=0x0\nplaceholder.m3u8\n",
        );
        for attributes in [
            "RESOLUTION=1280x720,CODECS=\"avc1.64001f,ec-3\"",
            "CODECS=\"hvc1.2.4.L123.B0,mp4a.40.2\"",
            "RESOLUTION=1920x1080",
        ] {
            let text = format!(
                "#EXTM3U\n{unknown}#EXT-X-STREAM-INF:BANDWIDTH=2000000,{attributes}\nvideo.m3u8\n"
            );
            let filtered = filter_variants(&text);
            assert_eq!(filtered.matches("#EXT-X-STREAM-INF:").count(), 1);
            assert!(filtered.contains("video.m3u8"), "{attributes}");
        }
    }

    #[test]
    fn a_variant_without_codecs_is_still_a_fallback_before_audio_only() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.2\"\naudio.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nunknown.m3u8\n";
        let filtered = filter_variants(text);
        assert!(filtered.contains("unknown.m3u8"));
        assert!(!filtered.contains("audio.m3u8"));
    }

    #[test]
    fn video_beats_audio_only_even_when_it_is_hevc() {
        let audio = "#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.2\"\naudio.m3u8\n";
        let hevc = "#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"hvc1.2.4.L123.B0,mp4a.40.2\"\nhevc.m3u8\n";
        let dolby = "#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"dvh1.05.06\"\ndolby.m3u8\n";
        let chosen = |variants: &[&str]| {
            filter_variants(&format!("#EXTM3U\n{}", variants.concat()))
                .lines()
                .last()
                .map(str::to_owned)
        };
        assert_eq!(chosen(&[audio, hevc]).as_deref(), Some("hevc.m3u8"));
        assert_eq!(chosen(&[audio, dolby]).as_deref(), Some("audio.m3u8"));
    }

    #[test]
    fn stream_tags_name_only_renditions_that_remain() {
        let stream = "#EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"a\",VIDEO=\"v\",SUBTITLES=\"s\",CLOSED-CAPTIONS=";
        let audio = "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"A\",URI=\"a.m3u8\"\n";
        let filtered = filter_variants(&format!("#EXTM3U\n{audio}{stream}\"cc\"\nvideo.m3u8\n"));
        assert!(filtered.contains(
            "#EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"a\"\nvideo.m3u8"
        ));
        let filtered = filter_variants(&format!("#EXTM3U\n{stream}NONE\nvideo.m3u8\n"));
        assert!(filtered.contains(
            "#EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"avc1.4d401f,mp4a.40.2\",CLOSED-CAPTIONS=NONE\n"
        ));
    }

    #[test]
    fn trimming_keeps_byte_ranges_resolvable() {
        let playlist = |ranges: &[(&str, &str)]| {
            let segments: String = ranges
                .iter()
                .map(|(range, uri)| format!("#EXTINF:4,\n#EXT-X-BYTERANGE:{range}\n{uri}\n"))
                .collect();
            format!("#EXTM3U\n{segments}#EXT-X-ENDLIST\n")
        };
        let trimmed =
            |ranges: &[(&str, &str)]| trim_to(&playlist(ranges), 9.0).map(|(text, _)| text);
        let chained = trimmed(&[("10@5", "a"), ("20", "a"), ("30", "a"), ("40", "a")])
            .expect("chained ranges");
        assert!(chained.contains("#EXT-X-BYTERANGE:30@35\na\n"));
        assert!(chained.contains("#EXT-X-BYTERANGE:40\na\n"));
        assert_eq!(trimmed(&[("10@5", "a"), ("20", "a"), ("30", "b")]), None);
        assert_eq!(trimmed(&[("10", "a"), ("20", "a"), ("30", "a")]), None);
        let overflow = format!("10@{}", u64::MAX);
        assert_eq!(trimmed(&[(&overflow, "a"), ("20", "a"), ("30", "a")]), None);
        assert!(
            trimmed(&[(&overflow, "a"), ("20", "a"), ("30@7", "b")])
                .expect("explicit restart")
                .contains("#EXT-X-BYTERANGE:30@7\nb\n")
        );
    }

    #[test]
    fn trimming_counts_the_discontinuities_it_removes() {
        let playlist = |header: &str| {
            format!(
                "#EXTM3U\n{header}#EXTINF:4,\na\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nb\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nc\n#EXT-X-ENDLIST\n"
            )
        };
        for (header, sequence) in [("", 1), ("#EXT-X-DISCONTINUITY-SEQUENCE:7\n", 8)] {
            let (trimmed, _) = trim_to(&playlist(header), 9.0).expect("trimmed");
            assert_eq!(trimmed.matches("#EXT-X-DISCONTINUITY-SEQUENCE:").count(), 1);
            assert!(trimmed.contains(&format!("#EXT-X-DISCONTINUITY-SEQUENCE:{sequence}\n")));
            assert!(trimmed.contains("\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nc\n"));
        }
    }
}
