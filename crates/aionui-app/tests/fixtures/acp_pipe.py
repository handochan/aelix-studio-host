"""Carries the Host's stdio to the test process, which plays the agent."""
import os
from pathlib import Path
import socket
import threading

peer = socket.socket(socket.AF_UNIX)
peer.connect(str(Path(__file__).with_name("agent.sock")))
# The test tells its conversations apart by their workspace.
peer.sendall((Path.cwd().name + "\n").encode())


def host_to_test():
    while data := os.read(0, 65536):
        peer.sendall(data)
    peer.shutdown(socket.SHUT_WR)


threading.Thread(target=host_to_test, daemon=True).start()
while data := peer.recv(65536):
    view = memoryview(data)
    while view:
        view = view[os.write(1, view):]
