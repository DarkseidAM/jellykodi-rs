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


def _video_stream(codec: str, width: int, height: int, index: int, video_range: str = "SDR", **extra) -> dict:
    stream = {
        "Type": "Video",
        "Index": index,
        "Codec": codec,
        "Width": width,
        "Height": height,
        "AspectRatio": "16:9",
        "VideoRangeType": video_range,
        "IsExternal": False,
        "IsTextSubtitleStream": False,
        "SupportsExternalStream": False,
    }
    stream.update(extra)
    return stream


def _audio_stream(codec: str, channels: int, index: int) -> dict:
    return {
        "Type": "Audio",
        "Index": index,
        "Codec": codec,
        "Channels": channels,
        "Language": "eng",
        "IsExternal": False,
        "IsTextSubtitleStream": False,
        "SupportsExternalStream": False,
    }


def _sub_stream(
    codec: str,
    index: int,
    external: bool,
    text: bool,
    item_id: str,
    source_id: str,
    display: str,
) -> dict:
    stream = {
        "Type": "Subtitle",
        "Index": index,
        "Codec": codec,
        "Language": "eng",
        "DisplayTitle": display,
        "IsExternal": external,
        "IsTextSubtitleStream": text,
        "SupportsExternalStream": external,
        "IsDefault": False,
        "IsForced": False,
    }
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
        "DirectStreamUrl": f"/Videos/{item_id}/stream",
        "TranscodingUrl": None,
        "MediaStreams": streams,
        "MediaAttachments": [],
    }


def _person(person_id: str, name: str, with_image: bool = False) -> dict:
    item = {
        "Id": person_id,
        "Type": "Person",
        "Name": name,
        "SortName": name,
        "MediaType": "Unknown",
        "Overview": f"Synthetic biography for {name}.",
    }
    if with_image:
        item["ImageTags"] = {"Primary": f"jf-img-{person_id}-p"}
    return item


def _people(*people: tuple[str, str, str]) -> list[dict]:
    # Item People credits carry Type "Actor" (real Jellyfin cast credits);
    # "Person" is what PERSON ITEMS carry in /Persons (see _person above).
    return [
        {"Id": pid, "Name": name, "Role": role, "Type": "Actor"} for pid, name, role in people
    ]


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
        "Studios": [{"Name": "JF Synthetic Studios"}],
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
        "Studios": [{"Name": "JF Synthetic Studios"}],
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
        "Studios": [{"Name": "JF Synthetic Studios"}],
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
        "Studios": [{"Name": "JF Synthetic Studios"}],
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
    sib = episode("jf-ep-sib", "JF Ep Sib", "jf-s1", 1, 3, _user_data())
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
        "UserData": _user_data(),
        "ImageTags": {"Primary": "jf-img-boxset-p"},
        "LinkedChildren": [
            {"ItemId": "jf-movie-1080", "Type": "Movie"},
            {"ItemId": "jf-movie-2160", "Type": "Movie"},
        ],
    }

    items.extend([movie_1080, movie_2160, movie_multi, show, *seasons, *episodes, boxset])
    return Library(items=items)
