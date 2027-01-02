"""Synthetic fixture library for the e2e harness.

Everything here is fabricated for a public repository: stable ids prefixed
``jf-``, invented names, and fake paths.  No real Jellyfin tokens, user ids,
item ids, titles, or file paths appear anywhere.
"""

from __future__ import annotations

from e2e.fakejellyfin.library import Library

TICKS_SECOND = 10_000_000
MOVIE_TICKS = 5_400 * TICKS_SECOND  # 90 minutes
EPISODE_TICKS = 2_520 * TICKS_SECOND  # 42 minutes


def _user_data(
    played: bool = False,
    play_count: int = 0,
    position_ticks: int = 0,
    last_played: str | None = None,
    favorite: bool = False,
) -> dict:
    return {
        "Played": played,
        "PlayCount": play_count,
        "PlaybackPositionTicks": position_ticks,
        "LastPlayedDate": last_played,
        "IsFavorite": favorite,
    }


def _stream_common(stream_type: str, index: int, codec: str, display: str, title: str) -> dict:
    """Fields every real MediaStream carries (Jellyfin 12's ffprobe-derived DTO).

    Synthetic values throughout; only the fields the sidecar parses carry
    behavior-relevant values (Codec/Language/Width/Height/...).
    """
    return {
        "Type": stream_type,
        "Index": index,
        "Codec": codec,
        "CodecTag": f"jf-{codec}-tag",
        "Language": "eng",
        "DisplayTitle": display,
        "Title": title,
        "Comment": "jf stream comment",
        "Profile": "main",
        "BitRate": 256_000,
        "Score": 0,
        "IsDefault": index == 1,
        "IsExternal": False,
        "IsForced": False,
        "IsHearingImpaired": False,
        "IsOriginal": False,
        "IsTextSubtitleStream": stream_type == "Subtitle",
        "SupportsExternalStream": stream_type == "Subtitle",
        "TimeBase": "1/1000000",
        "LocalizedDefault": "Default",
        "LocalizedExternal": "External",
        "LocalizedForced": "Forced",
        "LocalizedHearingImpaired": "Hearing Impaired",
        "LocalizedLanguage": "English",
        "LocalizedOriginal": "Original",
        "LocalizedUndefined": "Undefined",
    }


def _dv_fields() -> dict:
    """The Dolby Vision sidecar fields JF 12 attaches to DV streams."""
    return {
        "BlPresentFlag": 1,
        "DvBlSignalCompatibilityId": 1,
        "DvLevel": 6,
        "DvProfile": 8,
        "DvVersionMajor": 1,
        "DvVersionMinor": 0,
        "ElPresentFlag": 0,
        "RpuPresentFlag": 1,
        "Hdr10PlusPresentFlag": True,
        "VideoDoViTitle": "jf dv profile 8.1",
    }


def _video_stream(codec: str, width: int, height: int, index: int, video_range: str = "SDR", **extra) -> dict:
    stream = _stream_common("Video", index, codec, f"{height}p {codec.upper()}", f"jf video {index}")
    stream.update({
        "Width": width,
        "Height": height,
        "AspectRatio": "16:9",
        "VideoRangeType": video_range,
        "VideoRange": "SDR" if video_range == "SDR" else "HDR",
        "AverageFrameRate": 24,
        "RealFrameRate": 24,
        "ReferenceFrameRate": 24,
        "BitDepth": 8,
        "PixelFormat": "yuv420p",
        "NalLengthSize": "4",
        "Level": 40,
        "RefFrames": 4,
        "IsAVC": codec == "h264",
        "IsAnamorphic": False,
        "IsInterlaced": False,
        "ColorPrimaries": "bt709",
        "ColorSpace": "bt709",
        "ColorTransfer": "bt709",
    })
    if video_range.startswith("DV"):
        stream.update(_dv_fields())
    stream.update(extra)
    return stream


def _audio_stream(codec: str, channels: int, index: int) -> dict:
    stream = _stream_common("Audio", index, codec, f"{channels}ch {codec.upper()}", f"jf audio {index}")
    stream.update({
        "Channels": channels,
        "ChannelLayout": "stereo" if channels <= 2 else "7.1",
        "SampleRate": 48_000,
        "AudioSpatialFormat": "None",
    })
    return stream


def _sub_stream(
    codec: str,
    index: int,
    external: bool,
    text: bool,
    item_id: str,
    source_id: str,
    display: str,
) -> dict:
    stream = _stream_common("Subtitle", index, codec, display, f"jf sub {index}")
    stream.update({
        "IsExternal": external,
        "IsTextSubtitleStream": text,
        "SupportsExternalStream": external,
    })
    if external:
        stream["DeliveryUrl"] = f"/Videos/{item_id}/{source_id}/Subtitles/{index}/Stream.{codec}"
    return stream


def _source(
    source_id: str,
    item_id: str,
    name: str,
    streams: list[dict],
    bitrate: int,
    size: int,
    container: str = "mkv",
) -> dict:
    """One MediaSource with the full Jellyfin 12 source DTO (synthetic values)."""
    return {
        "Id": source_id,
        "Name": name,
        "Path": f"/jf-media/{item_id}/{source_id}.{container}",
        "Container": container,
        "Size": size,
        "Bitrate": bitrate,
        "RunTimeTicks": MOVIE_TICKS,
        "SupportsDirectPlay": True,
        "SupportsDirectStream": True,
        "SupportsTranscoding": True,
        "SupportsProbing": True,
        "DirectStreamUrl": f"/Videos/{item_id}/stream",
        "TranscodingUrl": None,
        "TranscodingSubProtocol": "hls",
        "MediaStreams": streams,
        "MediaAttachments": [],
        "Formats": [],
        "DefaultAudioStreamIndex": 1,
        "DefaultSubtitleStreamIndex": -1,
        "ETag": f"jf-etag-{source_id}",
        "Protocol": "File",
        "Type": "Default",
        "VideoType": "VideoFile",
        "GenPtsInput": False,
        "HasSegments": False,
        "IgnoreDts": False,
        "IgnoreIndex": False,
        "IsInfiniteStream": False,
        "IsRemote": False,
        "ReadAtNativeFramerate": False,
        "RequiresClosing": False,
        "RequiresLooping": False,
        "RequiresOpening": False,
        "UseMostCompatibleTranscodingProfile": False,
    }


def _person(person_id: str, name: str, with_image: bool = False) -> dict:
    item = {
        "Id": person_id,
        "Type": "Person",
        "Name": name,
        "SortName": name,
        "MediaType": "Unknown",
        "Overview": f"Synthetic biography for {name}.",
        "ServerId": "jf-server",
        "LocationType": "FileSystem",
        "ChannelId": None,
        "EndDate": "2025-01-01T00:00:00.000Z",
        "DateCreated": "2025-01-01T00:00:00.000Z",
        "ParentId": None,
        "BackdropImageTags": [],
        "GenreItems": [],
        "Genres": [],
        "People": [],
        "ProductionLocations": ["jf-film-location"],
        "RemoteTrailers": [],
        "Studios": [],
        "Taglines": [],
        "Tags": [],
    }
    if with_image:
        item["ImageTags"] = {"Primary": f"jf-img-{person_id}-p"}
    return item


def _people(*people: tuple[str, str, str]) -> list[dict]:
    # Item People credits carry Type "Actor" (real Jellyfin cast credits);
    # "Person" is what PERSON ITEMS carry in /Persons (see _person above).
    return [
        {"Id": pid, "Name": name, "Role": role, "Type": "Actor",
         "PrimaryImageTag": f"jf-img-{pid}-pp"}
        for pid, name, role in people
    ]


def _jf12_fields(item: dict) -> None:
    """Fill the item fields JF 12 always serializes but the templates leave
    implicit (synthetic values only; never clobbers explicit fixture data)."""
    item_type = item.get("Type")
    item.setdefault("ChannelId", None)
    item.setdefault("ServerId", "jf-server")
    item.setdefault("LocationType", "FileSystem")
    item.setdefault("PlayAccess", "Full")
    item.setdefault("CanDelete", True)
    item.setdefault("CanDownload", True)
    item.setdefault("EnableMediaSourceDisplay", True)
    item.setdefault("LockData", False)
    item.setdefault("LockedFields", [])
    item.setdefault("Etag", f"jf-etag-{item['Id']}")
    item.setdefault("DisplayPreferencesId", f"jf-dp-{item['Id']}")
    item.setdefault("BackdropImageTags", ["jf-img-backdrop"])
    item.setdefault("PrimaryImageAspectRatio", 1.78)
    item.setdefault("IsFolder", item_type in ("Series", "Season", "BoxSet"))
    item.setdefault("Taglines", [])
    item.setdefault("Tags", [])
    if item_type in ("Movie", "Episode"):
        item.setdefault("Container", "mkv")
        item.setdefault("HasSubtitles", True)
        item.setdefault("VideoType", "VideoFile")
        item.setdefault("ProductionYear", 2024)
        item.setdefault("OriginalTitle", f"JF Original {item.get('Name')}")
        item.setdefault("Genres", ["Drama"])
    if item_type == "Movie":
        item["Taglines"] = ["jf tagline"]
        item["Tags"] = ["jf-tag"]
        item.setdefault("ParentId", "jf-lib-movies")
        item.update({
            "Width": 1920,
            "Height": 1080,
            "IsHD": True,
            "CriticRating": 75,
            "OriginalLanguage": "en",
            "ProductionLocations": ["jf-film-location"],
            "CumulativeRunTimeTicks": MOVIE_TICKS,
            "LocalTrailerCount": 1,
            "SpecialFeatureCount": 1,
            "Chapters": [{
                "Name": "jf chapter 1",
                "StartPositionTicks": 0,
                "ImageDateModified": "2025-01-01T00:00:00.000Z",
            }],
            "ExternalUrls": [{
                "Name": "jf external",
                "Url": "http://jf-fake.invalid/item",
            }],
        })
        item.setdefault("RemoteTrailers", [{"Name": "jf trailer", "Url": "http://jf-fake.invalid/trailer"}])
    if item_type == "Episode":
        item.setdefault("CommunityRating", 7.7)
        item.setdefault("IndexNumberEnd", (item.get("IndexNumber") or 0) + 1)
        item.setdefault("SeasonName", "JF Season")
        item.setdefault("SeriesPrimaryImageTag", "jf-img-show-p")
        item.setdefault("SeriesStudio", "JF Synthetic Studios")
        item.setdefault("RemoteTrailers", [{"Name": "jf trailer", "Url": "http://jf-fake.invalid/trailer"}])
    if item_type in ("Episode", "Season"):
        item.setdefault("SeriesPrimaryImageTag", "jf-img-show-p")
        item.setdefault("ParentBackdropImageTags", ["jf-img-show-b"])
        item.setdefault("ParentBackdropItemId", "jf-show")
        item.setdefault("ParentLogoImageTag", "jf-img-show-logo")
        item.setdefault("ParentLogoItemId", "jf-show")
        item.setdefault("ParentPrimaryImageItemId", "jf-show")
        item.setdefault("ParentPrimaryImageTag", "jf-img-show-p")
        item.setdefault("ParentThumbImageTag", "jf-img-show-t")
        item.setdefault("ParentThumbItemId", "jf-show")
    if item_type == "Season":
        item.setdefault("Overview", "Synthetic season overview.")
        item.setdefault("ProductionYear", 2024)
        item.setdefault("Genres", [])
    if item_type == "Series":
        item["Tags"] = ["jf-tag"]
        item.update({
            "ParentId": "jf-lib-tv",
            "Status": "Continuing",
            "EndDate": "2025-01-01T00:00:00.000Z",
            "AirDays": ["Monday"],
            "AirTime": "21:00",
            "AirsAfterSeasonNumber": 2,
            "AirsBeforeEpisodeNumber": 1,
            "AirsBeforeSeasonNumber": 1,
            "RunTimeTicks": 3 * EPISODE_TICKS,
            "ChildCount": 2,
            "RecursiveItemCount": 8,
            "DateLastMediaAdded": "2025-01-15T10:00:00.000Z",
            "OriginalLanguage": "en",
            "OriginalTitle": "JF Show Original",
            "RemoteTrailers": [{"Name": "jf trailer", "Url": "http://jf-fake.invalid/trailer"}],
        })
    if item_type == "BoxSet":
        item.update({
            "ParentId": "jf-lib-boxsets",
            "DisplayOrder": "PremiereDate",
            "OfficialRating": "PG-13",
            "ProductionYear": 2025,
            "ChildCount": 2,
            "RecursiveItemCount": 2,
            "Genres": ["Drama"],
        })
    if item_type in ("Person", "Season", "BoxSet"):
        # JF 12 serializes PremiereDate on these types too (person "premiere"
        # metadata; season/boxset release date).
        item.setdefault("PremiereDate", "2020-06-15T00:00:00.000Z")
    # Derived last so they see every per-type default.
    item.setdefault("RemoteTrailers", [])
    item.setdefault("GenreItems", [
        {"Id": f"jf-genre-{n}", "Name": genre}
        for n, genre in enumerate(item.get("Genres") or [], start=1)
    ])


def build_library() -> Library:
    """Build the synthetic fixture library (see the Task 3 brief, Step 1)."""
    items: list[dict] = []

    # -- Persons (>= 6): used by GET /Persons and item People credits. --------
    people = [
        _person("jf-person-1", "Amara Voss", with_image=True),
        _person("jf-person-2", "Bela Quill"),
        _person("jf-person-3", "Corvin Dash", with_image=True),
        _person("jf-person-4", "Elowen Pyre"),
        _person("jf-person-5", "Finnick Grawl", with_image=True),
        _person("jf-person-6", "Mira Solstice"),
        _person("jf-person-7", "Orin Vael"),
    ]
    items.extend(people)
    credits = _people(
        ("jf-person-1", "Amara Voss", "Lead"),
        ("jf-person-2", "Bela Quill", "Supporting"),
        ("jf-person-3", "Corvin Dash", "Director"),
    )

    # -- Movies --------------------------------------------------------------
    movie_1080 = {
        "Id": "jf-movie-1080",
        "Type": "Movie",
        "MediaType": "Video",
        "Name": "JF Sample Movie 1080",
        "SortName": "JF Sample Movie 1080",
        "Overview": "Synthetic 1080p sample movie with a resume point.",
        "Path": "/jf-media/movies/jf-movie-1080.mkv",
        "RunTimeTicks": MOVIE_TICKS,
        "ProductionYear": 2021,
        "PremiereDate": "2021-03-04T00:00:00.000Z",
        "DateCreated": "2021-03-05T09:00:00.000Z",
        "OfficialRating": "PG-13",
        "CommunityRating": 7.4,
        "Genres": ["Drama", "Sci-Fi"],
        "Studios": [{"Id": "jf-studio-1", "Name": "JF Synthetic Studios"}],
        "People": credits,
        "ProviderIds": {"Imdb": "tt0000001", "Tmdb": "100001"},
        "UserData": _user_data(position_ticks=12_340_000_000),  # 1234_0000000
        "ImageTags": {"Primary": "jf-img-m1080-p"},
        "MediaSourceCount": 1,
        "MediaSources": [
            _source(
                "jf-ms-movie-1080",
                "jf-movie-1080",
                "1080p AVC AAC",
                [
                    _video_stream("h264", 1920, 1080, 0),
                    _audio_stream("aac", 2, 1),
                ],
                bitrate=8_000_000,
                size=4_000_000_000,
            )
        ],
    }

    movie_2160 = {
        "Id": "jf-movie-2160",
        "Type": "Movie",
        "MediaType": "Video",
        "Name": "JF Sample Movie 2160",
        "SortName": "JF Sample Movie 2160",
        "Overview": "Synthetic 2160p sample movie, already played.",
        "Path": "/jf-media/movies/jf-movie-2160.mkv",
        "RunTimeTicks": MOVIE_TICKS,
        "ProductionYear": 2022,
        "PremiereDate": "2022-05-06T00:00:00.000Z",
        "DateCreated": "2022-05-07T09:00:00.000Z",
        "OfficialRating": "PG",
        "CommunityRating": 8.1,
        "Genres": ["Adventure"],
        "Studios": [{"Id": "jf-studio-1", "Name": "JF Synthetic Studios"}],
        "People": credits,
        "ProviderIds": {"Tmdb": "100002"},
        "UserData": _user_data(played=True, play_count=2, last_played="2025-01-05T21:00:00.000Z"),
        "ImageTags": {"Primary": "jf-img-m2160-p", "Thumb": "jf-img-m2160-t"},
        "BackdropImageTags": ["jf-img-m2160-b"],
        "MediaSourceCount": 1,
        "MediaSources": [
            _source(
                "jf-ms-movie-2160",
                "jf-movie-2160",
                "2160p HEVC TrueHD Atmos",
                [
                    _video_stream("hevc", 3840, 2160, 0, video_range="HDR10"),
                    _audio_stream("truehd", 8, 1),
                ],
                bitrate=20_000_000,
                size=12_000_000_000,
            )
        ],
    }

    movie_multi = {
        "Id": "jf-movie-multi",
        "Type": "Movie",
        "MediaType": "Video",
        "Name": "JF Sample Movie Multi",
        "SortName": "JF Sample Movie Multi",
        "Overview": "Synthetic movie with two versions and four subtitle streams.",
        "Path": "/jf-media/movies/jf-movie-multi.mkv",
        "RunTimeTicks": MOVIE_TICKS,
        "ProductionYear": 2023,
        "PremiereDate": "2023-07-08T00:00:00.000Z",
        "DateCreated": "2025-01-15T10:00:00.000Z",
        "OfficialRating": "R",
        "CommunityRating": 6.9,
        "Genres": ["Thriller"],
        "Studios": [{"Id": "jf-studio-1", "Name": "JF Synthetic Studios"}],
        "People": credits,
        "ProviderIds": {"Imdb": "tt-not-a-number", "Tmdb": "100003"},
        "UserData": _user_data(favorite=True),
        "ImageTags": {"Primary": "jf-img-multi-p", "Thumb": "jf-img-multi-t"},
        "MediaSourceCount": 2,
        "MediaSources": [
            _source(
                "ms-2160",
                "jf-movie-multi",
                "2160p HEVC TrueHD Atmos DV HDR10Plus",
                [
                    _video_stream("hevc", 3840, 2160, 0, video_range="DV HDR10Plus", DvProfile=8),
                    _audio_stream("truehd", 8, 1),
                    _sub_stream("srt", 2, external=True, text=True, item_id="jf-movie-multi", source_id="ms-2160", display="English (SRT) External"),
                    _sub_stream("vtt", 3, external=True, text=True, item_id="jf-movie-multi", source_id="ms-2160", display="English (VTT) External"),
                    _sub_stream("pgs", 4, external=False, text=False, item_id="jf-movie-multi", source_id="ms-2160", display="English (PGS) Embedded"),
                    _sub_stream("dvdsub", 5, external=True, text=False, item_id="jf-movie-multi", source_id="ms-2160", display="English (DVD) External"),
                ],
                bitrate=24_000_000,
                size=15_000_000_000,
            ),
            _source(
                "ms-1080",
                "jf-movie-multi",
                "1080p AVC TrueHD Atmos",
                [
                    _video_stream("h264", 1920, 1080, 0),
                    _audio_stream("truehd", 8, 1),
                ],
                bitrate=10_000_000,
                size=6_000_000_000,
            ),
        ],
    }

    # -- Series: root carries SeriesId=jf-show while seasons/episodes carry
    #    SeriesId=jf-show-alt, exercising the sync's title-fallback merging. --
    show = {
        "Id": "jf-show",
        "Type": "Series",
        "MediaType": "Unknown",
        "SeriesId": "jf-show",
        "Name": "JF Show",
        "SortName": "JF Show",
        "Overview": "Synthetic series whose episodes carry a mismatched SeriesId.",
        "Path": "/jf-media/shows/jf-show",
        "ProductionYear": 2024,
        "PremiereDate": "2024-01-02T00:00:00.000Z",
        "DateCreated": "2024-01-03T09:00:00.000Z",
        "OfficialRating": "TV-14",
        "CommunityRating": 8.8,
        "Genres": ["Mystery"],
        "Studios": [{"Id": "jf-studio-1", "Name": "JF Synthetic Studios"}],
        "People": credits,
        "ProviderIds": {"Imdb": "tt0000002", "Tvdb": "200001", "Tmdb": "200002"},
        "UserData": _user_data(),
        "ImageTags": {"Primary": "jf-img-show-p"},
        "BackdropImageTags": ["jf-img-show-b"],
    }

    def season(season_id: str, name: str, number: int) -> dict:
        return {
            "Id": season_id,
            "Type": "Season",
            "MediaType": "Unknown",
            "Name": name,
            "SortName": name,
            "SeriesName": "JF Show",
            "SeriesId": "jf-show-alt",
            "ParentId": "jf-show",
            "IndexNumber": number,
            "DateCreated": "2024-01-04T09:00:00.000Z",
            "People": credits,
            "Studios": [],
            "UserData": _user_data(),
        }

    seasons = [season("jf-s0", "Specials", 0), season("jf-s1", "Season 1", 1)]

    def episode(
        episode_id: str,
        name: str,
        season_id: str,
        season_number: int,
        index: int,
        user_data: dict,
        extra: dict | None = None,
        with_primary_image: bool = False,
    ) -> dict:
        item = {
            "Id": episode_id,
            "Type": "Episode",
            "MediaType": "Video",
            "Name": name,
            "SortName": name,
            "SeriesName": "JF Show",
            "SeriesId": "jf-show-alt",
            "ParentId": season_id,
            "SeasonId": season_id,
            "ParentIndexNumber": season_number,
            "IndexNumber": index,
            "Overview": f"Synthetic overview for {name}.",
            "Path": f"/jf-media/shows/jf-show/season-{season_number:02d}/{episode_id}.mkv",
            "RunTimeTicks": EPISODE_TICKS,
            "PremiereDate": "2024-02-05T00:00:00.000Z",
            "DateCreated": "2024-02-06T09:00:00.000Z",
            "People": credits,
            "Studios": [],
            "UserData": user_data,
            "MediaSourceCount": 1,
            "MediaSources": [
                _source(
                    f"jf-ms-{episode_id}",
                    episode_id,
                    "1080p AVC AAC",
                    [
                        _video_stream("h264", 1920, 1080, 0),
                        _audio_stream("aac", 2, 1),
                    ],
                    bitrate=6_000_000,
                    size=2_000_000_000,
                )
            ],
        }
        if with_primary_image:
            item["ImageTags"] = {"Primary": f"jf-img-{episode_id}-p"}
        if extra:
            item.update(extra)
        return item

    # -- Sibling versions: jf-ep-sib is a merged two-version episode.  Real
    #    Jellyfin surfaces the alternate version's id as a MediaSource of the
    #    primary item (the alternate item itself is hidden from library
    #    queries), so the sibling id ``jf-ep-sib-alt`` lives here as the second
    #    version's MediaSource Id instead of a separate twin item.  This is the
    #    shape that produces the plan's sibling_map row
    #    ``jf-ep-sib-alt -> jf-ep-sib`` (schema.rs::item_sibling_pairs maps
    #    MediaSources[].Id -> item.id) and lets a sibling-keyed played state
    #    reach the primary's file via resolve_file_id's lookup_sibling fallback.
    # Issue #24: a re-queued episode (marked unplayed after a play) keeps its
    # LastPlayedDate while Played=false — the only state in which the real
    # /Shows/NextUp serializes Items[].UserData.LastPlayedDate:str. play_count
    # stays 0 so files.playCount stays NULL (the sync derives playCount from
    # `played` only; e2e/tests/test_sync_delta.py pins that).
    sib = episode("jf-ep-sib", "JF Ep Sib", "jf-s1", 1, 3,
                  _user_data(last_played="2025-01-09T20:00:00.000Z"))
    sib["MediaSources"].append(
        _source(
            "jf-ep-sib-alt",
            "jf-ep-sib",
            "720p AVC AAC",
            [
                _video_stream("h264", 1280, 720, 0),
                _audio_stream("aac", 2, 1),
            ],
            bitrate=3_000_000,
            size=1_000_000_000,
        )
    )
    sib["MediaSourceCount"] = 2

    episodes = [
        episode("jf-ep-intro", "JF Ep Intro", "jf-s0", 0, 1, _user_data(), with_primary_image=True,
                extra={
                    "MediaSegments": [
                        {
                            "Id": "jf-seg-intro-1",
                            "ItemId": "jf-ep-intro",
                            "Type": "Intro",
                            "StartTicks": 30 * TICKS_SECOND,
                            "EndTicks": 90 * TICKS_SECOND,
                        }
                    ]
                }),
        # Season 0 also holds the presence-filter probes.
        episode("jf-ep-missing", "JF Ep Missing", "jf-s0", 0, 2, _user_data(),
                extra={"IsMissing": True}),
        episode("jf-ep-unaired", "JF Ep Unaired", "jf-s0", 0, 3, _user_data(),
                extra={"IsVirtualUnaired": True, "PremiereDate": "2099-01-01T00:00:00.000Z"}),
        episode("jf-ep-a", "JF Ep A", "jf-s1", 1, 1,
                _user_data(played=True, play_count=1, last_played="2025-01-08T20:00:00.000Z"),
                with_primary_image=True),
        # The one in-progress episode: gives a resume entry and a NextUp candidate.
        episode("jf-ep-b", "JF Ep B", "jf-s1", 1, 2,
                _user_data(play_count=1, position_ticks=6_000_000_000,
                           last_played="2025-01-10T20:00:00.000Z")),
        sib,
    ]

    # -- BoxSet: two movies, reached via ParentId=jf-boxset&IncludeItemTypes=Movie.
    boxset = {
        "Id": "jf-boxset",
        "Type": "BoxSet",
        "MediaType": "Unknown",
        "Name": "JF Boxed Set",
        "SortName": "JF Boxed Set",
        "Overview": "Synthetic boxed set containing two sample movies.",
        "DateCreated": "2025-01-20T09:00:00.000Z",
        "People": [],
        "Studios": [{"Id": "jf-studio-1", "Name": "JF Synthetic Studios"}],
        "UserData": _user_data(),
        "ImageTags": {"Primary": "jf-img-boxset-p"},
        "LinkedChildren": [
            {"ItemId": "jf-movie-1080", "Type": "Movie"},
            {"ItemId": "jf-movie-2160", "Type": "Movie"},
        ],
    }

    # -- Dolby Vision stream metadata for the parity surface, on exactly the
    #    two episodes whose unions need it: jf-ep-missing (filtered out of
    #    every presence-filtered query but present in Items/Latest unions) and
    #    jf-ep-b (the in-progress episode feeding the resume union).  Only
    #    unmodeled stream metadata + VideoRangeType changes; the sidecar's
    #    hdr_type() therefore reports these synthetic streams as dolbyvision,
    #    which no test asserts on either episode.
    for ep in (episodes[1], episodes[4]):
        for stream in ep["MediaSources"][0]["MediaStreams"]:
            if stream["Type"] == "Video":
                stream["VideoRangeType"] = "DV HDR10Plus"
                stream["VideoRange"] = "HDR"
                stream.update(_dv_fields())

    # -- JF 12 surfaces top-level MediaStreams as the flattened union of every
    #    source's streams (movies and episodes only; seasons/series carry none).
    for item in (movie_1080, movie_2160, movie_multi, *episodes):
        item["MediaStreams"] = [
            stream
            for source in item["MediaSources"]
            for stream in source["MediaStreams"]
        ]

    views = [
        {
            "Id": "jf-lib-movies",
            "Type": "CollectionFolder",
            "MediaType": "Unknown",
            "Name": "JF Movies",
            "SortName": "JF Movies",
            "CollectionType": "movies",
            "ParentId": None,
            "IsFolder": True,
            "UserData": _user_data(),
            "People": [],
            "Studios": [],
            "ImageTags": {"Primary": "jf-img-lib-movies"},
        },
        {
            "Id": "jf-lib-tv",
            "Type": "CollectionFolder",
            "MediaType": "Unknown",
            "Name": "JF TV Shows",
            "SortName": "JF TV Shows",
            "CollectionType": "tvshows",
            "ParentId": None,
            "IsFolder": True,
            "UserData": _user_data(),
            "People": [],
            "Studios": [],
            "ImageTags": {"Primary": "jf-img-lib-tv"},
        },
        {
            "Id": "jf-lib-boxsets",
            "Type": "CollectionFolder",
            "MediaType": "Unknown",
            "Name": "JF Collections",
            "SortName": "JF Collections",
            "CollectionType": "boxsets",
            "ParentId": None,
            "IsFolder": True,
            "UserData": _user_data(),
            "People": [],
            "Studios": [],
            "ImageTags": {"Primary": "jf-img-lib-boxsets"},
        },
        {
            "Id": "jf-lib-music",
            "Type": "CollectionFolder",
            "MediaType": "Unknown",
            "Name": "JF Music",
            "SortName": "JF Music",
            "CollectionType": "music",
            "ParentId": None,
            "IsFolder": True,
            "UserData": _user_data(),
            "People": [],
            "Studios": [],
        },
    ]

    items.extend([
        movie_1080,
        movie_2160,
        movie_multi,
        show,
        *seasons,
        *episodes,
        boxset,
        *views,
    ])
    for item in items:
        _jf12_fields(item)
    return Library(items=items)
