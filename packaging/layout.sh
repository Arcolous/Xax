# Sourced by the installer and again by the privileged deployment script.
ID=
if [[ -r /etc/os-release ]]; then
    . /etc/os-release
elif [[ -r /usr/lib/os-release ]]; then
    . /usr/lib/os-release
fi

state=/var/lib/xax
if [[ $ID == steamos ]]; then
    binary=$state/xax
    firmware_dir=$state
    trust=$state/xax-trust.pem
    licenses=$state
    config=/etc
else
    binary=/usr/local/bin/xax
    firmware_dir=/usr/lib/firmware/xax
    trust=/usr/local/share/xax/xax-trust.pem
    licenses=/usr/local/share/licenses/xax
    config=/usr/local/lib
fi
