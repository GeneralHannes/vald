# A UDP relay that holds every packet back by DELAY seconds, each way: a slow network
# for mosh (which talks UDP), so it can be compared with vald on an equal footing.
#   python3 udpdelay.py LISTEN_PORT TARGET_PORT DELAY_SECONDS
import heapq, socket, sys, threading, time

listen, target, delay = int(sys.argv[1]), int(sys.argv[2]), float(sys.argv[3])
front = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)  # faces mosh-client
front.bind(("127.0.0.1", listen))
back = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)   # faces mosh-server
back.connect(("127.0.0.1", target))
client = None
queue, lock, wake = [], threading.Lock(), threading.Condition()

def later(sock, data, addr):
    with wake:
        heapq.heappush(queue, (time.monotonic() + delay, id(data), sock, data, addr))
        wake.notify()

def sender():
    while True:
        with wake:
            while not queue or queue[0][0] > time.monotonic():
                wake.wait(None if not queue else queue[0][0] - time.monotonic())
            _, _, sock, data, addr = heapq.heappop(queue)
        try:
            sock.sendto(data, addr) if addr else sock.send(data)
        except OSError:
            pass

def from_client():
    global client
    while True:
        data, addr = front.recvfrom(65536)
        client = addr
        later(back, data, None)

def from_server():
    while True:
        data = back.recv(65536)
        if client:
            later(front, data, client)

for f in (sender, from_client, from_server):
    threading.Thread(target=f, daemon=True).start()
threading.Event().wait()
