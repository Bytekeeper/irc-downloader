import json
import sys
from urllib.parse import parse_qsl, urlencode
from urllib.request import Request, urlopen

import xbmc
import xbmcaddon
import xbmcgui
import xbmcplugin

NAME = "IRC Downloader"
LISTS = {"streaming": "Streaming", "cinema": "In cinemas"}
POSTERS = "https://image.tmdb.org/t/p/w342"
# The app itself waits up to 5 seconds for search results.
TIMEOUT = 15
REFRESH_SECONDS = 3

PLUGIN_URL = sys.argv[0]
HANDLE = int(sys.argv[1])


def call_app(path, body=None):
    settings = xbmcaddon.Addon().getSettings()
    url = f"http://{settings.getString('address')}:{settings.getInt('port')}{path}"
    data = None if body is None else json.dumps(body).encode()
    request = Request(url, data, {"Content-Type": "application/json"})
    with urlopen(request, timeout=TIMEOUT) as response:
        return response.read()


def notify(text, icon=xbmcgui.NOTIFICATION_INFO):
    xbmcgui.Dialog().notification(NAME, text, icon)


def plugin_url(**parameters):
    return f"{PLUGIN_URL}?{urlencode(parameters)}"


def add_item(item, is_folder, **parameters):
    xbmcplugin.addDirectoryItem(HANDLE, plugin_url(**parameters), item, is_folder)


def show_lists():
    add_item(xbmcgui.ListItem("Search"), False, ask="query")
    for key, label in LISTS.items():
        add_item(xbmcgui.ListItem(label), True, list=key)
    add_item(xbmcgui.ListItem("Downloads"), True, downloads="all")


def show_titles(key):
    hot = json.loads(call_app("/hot"))
    if hot is None:
        notify("The app has not loaded its hot list")
        return
    xbmcplugin.setPluginCategory(HANDLE, LISTS[key])
    xbmcplugin.setContent(HANDLE, "movies")
    # Keeps the order by popularity, and our labels with the year.
    xbmcplugin.addSortMethod(HANDLE, xbmcplugin.SORT_METHOD_UNSORTED, labelMask="%L")
    for title in hot[key]:
        name, year = title["title"], title["year"]
        item = xbmcgui.ListItem(f"{name} ({year})" if year else name)
        info = item.getVideoInfoTag()
        info.setTitle(name)
        if year:
            info.setYear(int(year))
        plot = title["description"] or ""
        if title["rating"] is not None:
            info.setRating(title["rating"])
            # Most views show the description but not the rating.
            plot = f"★ {title['rating']:.1f}\n{plot}"
        info.setPlot(plot)
        if title["poster"]:
            poster = POSTERS + title["poster"]
            item.setArt({"poster": poster, "thumb": poster})
        add_item(item, True, search=name)


def ask_for_search():
    query = xbmcgui.Dialog().input("Search").strip()
    if query:
        # As a page of its own, so that going back does not open the keyboard again.
        xbmc.executebuiltin(f"Container.Update({plugin_url(search=query)})")


def show_results(query):
    answer = json.loads(call_app("/search?" + urlencode({"query": query})))
    xbmcplugin.setPluginCategory(HANDLE, query)
    for refusal in answer["refusals"]:
        notify(f"{refusal['channel']}: {refusal['reason']}", xbmcgui.NOTIFICATION_WARNING)
    if not answer["results"]:
        notify(f"No results for {query}")
    for result in answer["results"]:
        details = [result["size"], result["nick"]]
        item = xbmcgui.ListItem(" · ".join([result["fileName"], *filter(None, details)]))
        add_item(item, False, download=json.dumps(result))


def download(result):
    if xbmcgui.Dialog().yesno(NAME, f"Download {result['fileName']}?"):
        call_app("/download", result)
        notify(f"Requested {result['fileName']}")


def status_text(status):
    if isinstance(status, str):
        return {"SenderAbsent": "Unavailable"}.get(status, status)
    if "Failed" in status:
        return f"Failed: {status['Failed']}"
    if "Delayed" in status:
        return f"Delayed: {status['Delayed']['reason']}"
    if "Progress" in status:
        transferred, size = status["Progress"]["transferred"], status["Progress"]["file_size"]
        if size:
            return f"{100 * transferred // size} % of {size / 1e6:.0f} MB"
        return f"{transferred / 1e6:.0f} MB"
    return next(iter(status))


def show_downloads():
    downloads = json.loads(call_app("/downloads"))
    xbmcplugin.setPluginCategory(HANDLE, "Downloads")
    labels = [f"{status_text(d['status'])} · {d['fileName']}" for d in sorted(downloads, key=lambda d: d["id"])]
    for label in labels or ["No downloads"]:
        add_item(xbmcgui.ListItem(label), False, nothing="to do")
    xbmcplugin.endOfDirectory(HANDLE, cacheToDisc=False)
    # Kodi starts this script again for the refresh, which then plans the next one.
    stopping = xbmc.Monitor().waitForAbort(REFRESH_SECONDS)
    if not stopping and xbmc.getInfoLabel("Container.FolderPath") == PLUGIN_URL + sys.argv[2]:
        xbmc.executebuiltin("Container.Refresh")


def main():
    parameters = dict(parse_qsl(sys.argv[2].lstrip("?")))
    try:
        if "nothing" in parameters:
            return
        if "ask" in parameters:
            ask_for_search()
            return
        if "downloads" in parameters:
            show_downloads()
            return
        if "download" in parameters:
            download(json.loads(parameters["download"]))
            return
        if "search" in parameters:
            show_results(parameters["search"])
        elif "list" in parameters:
            show_titles(parameters["list"])
        else:
            show_lists()
        xbmcplugin.endOfDirectory(HANDLE)
    except OSError as error:
        xbmc.log(f"{NAME}: {error}", xbmc.LOGERROR)
        notify("Could not reach the app", xbmcgui.NOTIFICATION_ERROR)
        xbmcplugin.endOfDirectory(HANDLE, succeeded=False)


main()
