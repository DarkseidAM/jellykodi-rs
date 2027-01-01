"""Fake xbmcgui — ListItem/VideoInfoTag, Dialog, Window(10000) property bag."""

from . import get_recorder

NOTIFICATION_INFO = "info"
NOTIFICATION_WARNING = "warning"
NOTIFICATION_ERROR = "error"


class VideoInfoTag:
    """Records every metadata setter the addon uses onto plain attributes."""

    def __init__(self):
        self.media_type = None
        self.title = None
        self.plot = None
        self.year = None
        self.duration = None
        self.resume_point = None
        self.genres = []
        self.studios = []
        self.mpaa = None
        self.rating = None
        self.rating_votes = 0
        self.rating_type = ""
        self.rating_is_default = False
        self.sort_title = None
        self.tagline = None
        self.tvshow_title = None
        self.season = None
        self.episode = None
        self.cast = []
        self.unique_ids = {}
        self.default_unique_id = ""
        self.video_streams = []
        self.audio_streams = []
        self.subtitle_streams = []

    def setMediaType(self, media_type):
        self.media_type = media_type

    def setTitle(self, title):
        self.title = title

    def setPlot(self, plot):
        self.plot = plot

    def setYear(self, year):
        self.year = year

    def setDuration(self, duration):
        self.duration = duration

    def setResumePoint(self, resume, totaltime):
        self.resume_point = (resume, totaltime)

    def addVideoStream(self, stream):
        self.video_streams.append(stream)

    def addAudioStream(self, stream):
        self.audio_streams.append(stream)

    def addSubtitleStream(self, stream):
        self.subtitle_streams.append(stream)

    def setGenres(self, genres):
        self.genres = list(genres)

    def setStudios(self, studios):
        self.studios = list(studios)

    def setMpaa(self, mpaa):
        self.mpaa = mpaa

    def setRating(self, rating, votes=0, type="default", isDefault=False):
        self.rating = rating
        self.rating_votes = votes
        self.rating_type = type
        self.rating_is_default = isDefault

    def setSortTitle(self, sort_title):
        self.sort_title = sort_title

    def setTagLine(self, tagline):
        self.tagline = tagline

    def setTvShowTitle(self, title):
        self.tvshow_title = title

    def setSeason(self, season):
        self.season = season

    def setEpisode(self, episode):
        self.episode = episode

    def setCast(self, cast):
        self.cast = list(cast)

    def setUniqueIDs(self, uniqueids, defaultuniqueid=""):
        self.unique_ids = dict(uniqueids)
        self.default_unique_id = defaultuniqueid


class ListItem:
    """Directory/resolved item. `path` stays None unless explicitly passed —
    widget directory items must not carry path= (Kodi 22 crash workaround).
    Every constructed item is recorded to recorder.list_items."""

    def __init__(self, label=None, path=None, offscreen=False):
        self.label = label
        self.path = path
        self.offscreen = offscreen
        self.label2 = None
        self.art = {}
        self.properties = {}
        self.subtitles = []
        self.video_info_tag = VideoInfoTag()
        get_recorder().list_items.append(self)

    def setArt(self, art):
        self.art = dict(art)

    def setProperty(self, key, value):
        self.properties[key] = value

    def getProperty(self, key):
        return self.properties.get(key, "")

    def setLabel2(self, label2):
        self.label2 = label2

    def setSubtitles(self, subtitles):
        self.subtitles = list(subtitles)

    def getVideoInfoTag(self):
        return self.video_info_tag

    def getPath(self):
        return self.path if self.path is not None else ""


class Dialog:
    def select(self, heading, options):
        """Pops recorder.select_answers (default -1 = cancelled)."""
        rec = get_recorder()
        rec.dialogs.append(
            {"type": "select", "heading": heading, "options": list(options)}
        )
        if rec.select_answers:
            return rec.select_answers.popleft()
        return -1

    def notification(self, heading, message, icon=NOTIFICATION_INFO, time=5000, sound=True):
        get_recorder().notifications.append(
            {"heading": heading, "message": message, "icon": icon, "time": time, "sound": sound}
        )

    def ok(self, heading, message):
        get_recorder().dialogs.append({"type": "ok", "heading": heading, "message": message})

    def yesno(self, heading, message):
        rec = get_recorder()
        rec.dialogs.append(
            {"type": "yesno", "heading": heading, "message": message}
        )
        if rec.yesno_answers:
            return bool(rec.yesno_answers.popleft())
        return False


class DialogProgress:
    def __init__(self):
        self._rec = get_recorder()
        self._closed = False

    def create(self, heading, message=""):
        self._heading = heading
        self._message = message
        self._rec.progress_events.append(
            {"type": "create", "heading": heading, "message": message}
        )

    def update(self, percent, message=""):
        self._message = message
        self._rec.progress_events.append(
            {"type": "update", "percent": percent, "message": message}
        )

    def iscanceled(self):
        return bool(self._rec.progress_cancel)

    def close(self):
        if not self._closed:
            self._closed = True
            self._rec.progress_events.append({"type": "close"})


class Window:
    """Window(10000) (home) property bag — all windows share the LIVE
    recorder.window_props dict."""

    def __init__(self, window_id=0):
        self.window_id = window_id

    def _props(self):
        return get_recorder().window_props

    def setProperty(self, key, value):
        self._props()[key] = value

    def getProperty(self, key):
        return self._props().get(key, "")

    def clearProperty(self, key):
        self._props().pop(key, None)
