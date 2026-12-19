server {
    listen 80;
    server_name lui.omni-project.com;
    return 301 https://$host$request_uri;
}

server {
    listen 443 ssl;
    server_name lui.omni-project.com;

    ssl_certificate     /etc/letsencrypt/live/omni-project-wildcard/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/omni-project-wildcard/privkey.pem;
    ssl_protocols       TLSv1.2 TLSv1.3;

    client_max_body_size 512m;

    location / {
        proxy_pass http://127.0.0.1:3478;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_read_timeout 86400;
    }
}
